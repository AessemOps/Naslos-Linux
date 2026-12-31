//! Shared API state: auth config, the metrics manager and (later) the ported
//! service clients.

use crate::auth::UserInfo;
use crate::metrics::Manager;
use std::net::IpAddr;
use std::sync::Arc;

/// Trusted-source CIDR. Mirrors the Go `Middleware`'s parsed `trustedCIDRs`.
pub struct Cidr {
    base: Option<IpAddr>,
    len: u8,
}

impl Cidr {
    pub fn parse(s: &str) -> Option<Self> {
        let net = s.trim().parse::<ipnet::IpNet>().ok()?;
        Some(Self {
            base: Some(net.addr()),
            len: net.prefix_len(),
        })
    }

    pub fn contains(&self, ip: &IpAddr) -> bool {
        match (self.base, ip) {
            (Some(IpAddr::V4(b)), IpAddr::V4(x)) => ipnet::Ipv4Net::new(b, self.len)
                .map(|n| n.contains(x))
                .unwrap_or(false),
            (Some(IpAddr::V6(b)), IpAddr::V6(x)) => ipnet::Ipv6Net::new(b, self.len)
                .map(|n| n.contains(x))
                .unwrap_or(false),
            _ => false,
        }
    }
}

pub struct AppState {
    pub proxy_secret: String,
    pub trusted_cidrs: Vec<Cidr>,
    /// Append-only audit chain (FR-AUD). Fail-closed: a log that cannot be
    /// opened refuses the API at startup; a degraded log refuses mutations.
    pub audit: crate::audit::AuditLog,
    pub metrics: Manager,
    /// Present once the Talos CLI adapter is wired (S1 keeps it optional).
    pub talos: Option<Arc<crate::talos::TalosClient>>,
    /// The agent client (S2). Absent when `AGENT_TOKEN` is unset.
    pub agent: Option<Arc<crate::agent::Client>>,
    /// The QEMU supervisor client (FR-VMT). Absent when `VMD_TOKEN` is unset
    /// (virt disabled).
    pub vmd: Option<Arc<crate::vmd::Client>>,
    /// The file broker client (FR-FILE). Absent when unconfigured or when
    /// construction failed; `files_config_error` records the latter so quiesce
    /// hooks fail closed instead of skipping.
    pub files: Option<Arc<crate::files::Client>>,
    pub files_config_error: Option<String>,
    /// The VM records (vms.json on the state PVC).
    pub vms: Arc<crate::virt::Store>,
    /// The share definitions (S3b); interior-mutable for the CRUD handlers.
    pub shares: std::sync::Mutex<crate::shares::Manager>,
    /// The SMB account mirror (S3c).
    pub samba_users: std::sync::Mutex<crate::shares::SambaUserStore>,
    /// The LDAP identity client (S3a). Absent when LDAP config is unusable.
    pub identity: Option<Arc<crate::identity::Client>>,
    /// Per-uid regulation for self-service password changes (FR-IDN-20).
    pub account_guard: crate::server::account::Guard,
    /// Validated external-directory configuration (FR-EXT phase 1). Disabled
    /// unless `EXTERNAL_DIRECTORY_ENABLED=true`; it does not participate in
    /// request-time authentication yet.
    pub external_directory: crate::directory::Store,
    /// The chart-repository manager (S4d). Absent when no cache is configured.
    pub charts: Option<Arc<crate::chartsrepo::Manager>>,
    /// The swappable catalog snapshot (S4d).
    pub catalog: Arc<CatalogHolder>,
    /// The installed-app manager (S4e). Absent when chart repos are unavailable.
    pub app_manager: Option<Arc<crate::apps::Manager>>,
    /// The in-memory async app-job registry (S4e).
    pub app_jobs: Arc<crate::server::app_jobs::AppJobManager>,
    /// The primary base domain app subdomains hang off.
    pub base_domain: String,
    /// The declarative DNS provider registry (S5a).
    pub providers: Arc<crate::providers::Registry>,
    /// The base-domain store (S5d).
    pub domains: Arc<crate::certs::Store>,
    /// The certificate reconciler (S5d), present when a kube client is available.
    pub certs: Option<Arc<dyn crate::certs::Reconciler>>,
    /// The Authelia SSO syncer (S5d).
    pub sso: Option<Arc<dyn crate::authelia::Syncer>>,
    /// The Kubernetes client (S5c), used for Secret writes and discovery.
    pub kube: Option<Arc<crate::kube::Client>>,
    /// The chart-declared SSO domain seed (`SSO_DOMAINS`).
    pub sso_domains: Vec<String>,
    /// The apps namespace (Secrets, Certificates).
    pub apps_namespace: String,
    /// The dynamic-DNS manager (S5f). Absent when DDNS is disabled.
    pub ddns: Option<Arc<crate::ddns::Manager>>,
    /// The ntfy notification manager (S6a).
    pub notifications: Arc<crate::notifications::Manager>,
    /// The generic webhook alert channel (FR-ALT).
    pub webhook: Arc<crate::webhook::Manager>,
    /// The SMTP/email alert channel (FR-ALT-07).
    pub smtp: Arc<crate::smtp::Manager>,
    /// The syslog alert channel (FR-ALT-09).
    pub syslog: Arc<crate::syslog::Manager>,
    /// Capacity/quota alert policy and its persisted fired state (FR-ALT-10/11/12).
    pub alert_policy: Arc<crate::alert_policy::Store>,
    /// Hot-spare auto-activation counters and latches (FR-STO-13, D4).
    pub spare_autoreplace: Arc<crate::spare_autoreplace::Store>,
    /// The day-2 host network change manager (FR-NET).
    pub network: Arc<crate::network::Manager>,
    /// The operator-registered datasets an app may mount (D3/F1).
    pub datasets_registry: Arc<crate::datasets::Registry>,
    /// API-owned node settings (D1): toggles that survive a web upgrade.
    pub node_settings: Arc<crate::node_settings::Store>,
    /// Model-connection egress policy inputs (FR-RAG-03), from chart env.
    pub ai_net: crate::ai::AiNetConfig,
    /// Per-dataset indexing runtime state and change triggers (FR-RAG, C2).
    pub rag: Arc<crate::rag::RagManager>,
    /// NetBird remote-access guarded apply, status and alert state (FR-NB).
    pub remote_access: Arc<crate::remote_access::Manager>,
    /// Per-user Easy/Advanced preferences keyed by uid (FR-EASY-03).
    pub account_preferences: Arc<crate::account_preferences::Preferences>,
    /// Network NUT client runtime (FR-UPS): the poll/supervisor state.
    pub ups: Arc<crate::ups::Runtime>,
    /// Scheduled SMART self-tests (FR-DHK-07): per-disk start/result state.
    pub smart_selftests: Arc<crate::smart_selftest_schedule::Store>,
    /// The buddy receiver manager (S6e). Present on every install; `None` in
    /// the manager means receive is not configured and peers get 503.
    pub buddy: Arc<crate::server::buddy::BuddyManager>,
    /// The async instance-side buddy send jobs (S6i).
    pub buddy_jobs: Arc<crate::server::buddy_send::BuddyJobManager>,
    /// The scheduled-backup store (S6j).
    pub buddy_schedules: Arc<crate::server::buddy_schedules::ScheduleStore>,
    /// Scheduled storage maintenance: periodic snapshots and scrubs (FR-STO-10/11).
    pub storage_schedules: Arc<crate::server::storage_schedules::StorageScheduleStore>,
    /// S3-compatible cloud backup (FR-REP-11/12/13). `None` only when the
    /// subsystem failed to construct; routes then answer 503.
    pub cloud: Option<Arc<crate::cloud::Cloud>>,
    /// In-memory local replication jobs (FR-REP).
    pub replication_jobs: Arc<crate::server::replication::ReplicationJobManager>,
    /// Release facts and the upgrader Job wiring (FR-UPD).
    pub system: crate::system::Config,
    /// The release update checker; `None` when updates are disabled.
    pub updates: Option<Arc<crate::system::Checker>>,
    /// The MCP endpoint state (FR-MCP): the token store and failure backoff.
    pub mcp: crate::mcp::McpState,
    /// Bounded historical reporting (FR-RPT). Disabled or unopenable stores
    /// answer "history unavailable" and never affect live metrics.
    pub reporting: Arc<crate::reporting::Reporter>,
    /// Guided storage setup (FR-SETUP): the per-process consent HMAC key and
    /// the in-memory apply job manager.
    pub setup: Arc<crate::server::setup::SetupState>,
    /// Share-link records (`share-links.json`, FR-LINK).
    pub share_links: Arc<crate::share_links::Store>,
    /// In-memory share-listener rate limits, password backoff and download cap.
    pub share_runtime: Arc<crate::share_links::Runtime>,
    /// Per-user search/Ask rate limits (FR-RAG-17, C3).
    pub search_runtime: Arc<crate::search::SearchRuntime>,
}

/// Holds the current catalog snapshot; refresh replaces it atomically.
#[derive(Default)]
pub struct CatalogHolder {
    inner: std::sync::Mutex<Option<Arc<crate::catalog::Catalog>>>,
}

impl CatalogHolder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn load(&self) -> Option<Arc<crate::catalog::Catalog>> {
        self.inner.lock().unwrap().clone()
    }

    pub fn store(&self, catalog: Arc<crate::catalog::Catalog>) {
        *self.inner.lock().unwrap() = Some(catalog);
    }
}

impl AppState {
    /// Emit a `job_failure` alert (FR-ALT-13) for a job that has no dedicated
    /// event. Buddy and cloud backups keep their more specific
    /// `backup_failure` event; everything else routes here.
    pub async fn notify_job_failure(&self, kind: &str, subject: &str, error: &str) {
        let notif = crate::notifications::Notification {
            title: format!("{kind} failed: {subject}"),
            message: format!("The {kind} for {subject} failed: {error}"),
            severity: crate::notifications::SEVERITY_ERROR.to_string(),
            tags: vec!["warning".to_string()],
        };
        crate::webhook::deliver_logged(
            &self.notifications,
            &self.webhook,
            &self.smtp,
            &self.syslog,
            crate::notifications::EVENT_JOB_FAILURE,
            &notif,
        )
        .await;
    }

    /// Record a storage-schedule failure and alert once (FR-ALT-13). Only a
    /// terminal failure alerts: the retryable agent-down window is owned by the
    /// health watcher's agent-unreachable alert, so a transient outage does not
    /// spam a job_failure per tick.
    pub async fn fail_storage_schedule(
        &self,
        entry: &crate::server::storage_schedules::StorageSchedule,
        error: &str,
    ) {
        self.storage_schedules
            .record_result(&entry.id, "failed", error);
        let what = match entry.kind {
            crate::server::storage_schedules::ScheduleKind::Snapshot => "scheduled snapshot",
            crate::server::storage_schedules::ScheduleKind::Scrub => "scheduled scrub",
        };
        self.notify_job_failure(what, &entry.target, error).await;
    }

    /// Build from the process env, fail-closed like the Go server.
    pub fn from_env() -> Result<Self, String> {
        let proxy_secret = std::env::var("PROXY_SHARED_SECRET").unwrap_or_default();
        if proxy_secret.is_empty() {
            return Err(
                "PROXY_SHARED_SECRET is required; set it from the naslos-proxy Secret".into(),
            );
        }
        let cidr_env =
            std::env::var("TRAEFIK_CIDR").unwrap_or_else(|_| "10.244.0.0/16".to_string());
        let trusted_cidrs = parse_cidrs(&cidr_env)?;
        let audit = crate::audit::AuditLog::from_env()
            .map_err(|e| format!("audit log unavailable (fail closed): {e}"))?;

        let apps_namespace =
            std::env::var("APPS_NAMESPACE").unwrap_or_else(|_| "naslos-apps".to_string());
        let kube = Some(Arc::new(crate::kube::Client::new(&apps_namespace)));
        let domains_store = Arc::new(crate::certs::Store::from_env());
        if let Err(e) = domains_store.load() {
            tracing::warn!("could not load domains: {e}");
        }
        let sso_domains: Vec<String> = std::env::var("SSO_DOMAINS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        let (charts, catalog) = build_chart_repos();
        // Node settings load (and seed from legacy Helm values) before the
        // dataset registry, so the Buddy-store overlap guard sees the real
        // receive path.
        let node_settings = Arc::new(crate::node_settings::Store::from_env());
        let datasets_registry = Arc::new(crate::datasets::Registry::new(
            &std::env::var("DATASETS_CONFIG")
                .unwrap_or_else(|_| "/var/lib/naslos/datasets.json".to_string()),
            &node_settings.receive_host_path(),
        ));
        let providers = Arc::new(crate::providers::Registry::load(
            &std::env::var("DDNS_PROVIDERS_DIR").unwrap_or_default(),
        ));
        let agent = match crate::agent::Client::from_env() {
            Ok(client) => Some(Arc::new(client)),
            Err(e) => {
                tracing::error!("agent client unavailable: {e}");
                None
            }
        };
        let ddns = build_ddns(&providers, &kube, &apps_namespace);
        // Shared live remote-access state for Private app exposure (FR-NB-13).
        // The selected managed domain is known from the domain store at
        // startup; `known` stays false until the first live NetBird poll so
        // startup reconciliation never treats a not-yet-observed NetBird as
        // disconnected and deletes owned Private records.
        let remote_exposure = Arc::new(std::sync::RwLock::new(crate::apps::RemoteExposure {
            known: false,
            connected: false,
            netbird_ip: None,
            managed_domain: crate::remote_access::selected_managed_domain_base(
                &domains_store.list(),
            ),
        }));
        let app_manager = build_app_manager(
            &charts,
            &catalog,
            kube.as_ref(),
            &domains_store,
            &sso_domains,
            &apps_namespace,
            Some(datasets_registry.clone()),
            ddns.as_ref().map(|manager| manager.store_arc()),
            agent.clone(),
            remote_exposure.clone(),
        );

        let certs: Option<Arc<dyn crate::certs::Reconciler>> = kube.as_ref().map(|k| {
            Arc::new(crate::certs::KubeReconciler::new(
                k.clone(),
                &apps_namespace,
            )) as Arc<dyn crate::certs::Reconciler>
        });
        let sso: Option<Arc<dyn crate::authelia::Syncer>> = kube.as_ref().map(|k| {
            let ns = std::env::var("NASLOS_NAMESPACE").unwrap_or_else(|_| "naslos".to_string());
            Arc::new(crate::authelia::KubeSyncer::new(k.clone(), &ns))
                as Arc<dyn crate::authelia::Syncer>
        });
        let talos = crate::talos::TalosClient::from_env().map(Arc::new);
        // One lock serializes every full-machine-config mutation across the
        // FR-NET and remote-access surfaces (no cross-revert lockout).
        let node_config_lock = Arc::new(tokio::sync::Mutex::new(()));
        let remote_access = crate::remote_access::Manager::from_env_with_lock(
            talos.clone(),
            kube.clone(),
            node_config_lock.clone(),
        );
        if let Some(kube_client) = &kube {
            let management_dns = Arc::new(crate::dnsrecords::DnsService::new(
                Some(kube_client.clone()),
                &apps_namespace,
                domains_store.clone(),
                ddns.as_ref().map(|manager| manager.store_arc()),
            )) as Arc<dyn crate::dnsrecords::ManagementDns>;
            remote_access.set_management_dns(management_dns);
        }
        let remote_pending = {
            let remote = remote_access.clone();
            Arc::new(move || remote.pending())
        };
        let network = crate::network::Manager::from_env_with(
            talos.clone(),
            kube.clone(),
            node_config_lock,
            remote_pending,
        );
        let (files, files_config_error) = match crate::files::Client::from_env() {
            Ok(Some(client)) => (Some(Arc::new(client)), None),
            Ok(None) => (None, None),
            Err(e) => {
                tracing::error!("files broker client configuration error: {e}");
                (None, Some(e))
            }
        };
        Ok(Self {
            proxy_secret,
            trusted_cidrs,
            audit,
            metrics: Manager::new(),
            talos,
            agent,
            vmd: match crate::vmd::Client::from_env() {
                Ok(client) => Some(Arc::new(client)),
                Err(e) => {
                    tracing::info!("vmd client unavailable: {e}");
                    None
                }
            },
            files,
            files_config_error,
            vms: Arc::new(crate::virt::Store::from_env()),
            shares: std::sync::Mutex::new(crate::shares::Manager::from_env()),
            samba_users: std::sync::Mutex::new(crate::shares::SambaUserStore::from_env()),
            identity: match crate::identity::Client::from_env() {
                Ok(client) => Some(Arc::new(client)),
                Err(e) => {
                    tracing::error!("identity/LDAP client unavailable: {e}");
                    None
                }
            },
            account_guard: crate::server::account::Guard::default(),
            external_directory: match crate::directory::Store::from_env() {
                Ok(store) => store,
                Err(e) => {
                    // Never include credential material here: errors name the
                    // variable or secret path, never the password. A bad
                    // external-directory config disables that optional source
                    // only; the internal directory and the API keep working.
                    tracing::error!("external directory disabled: {e}");
                    crate::directory::Store::disabled()
                }
            },
            charts: charts.clone(),
            catalog,
            app_manager,
            app_jobs: Arc::new(crate::server::app_jobs::AppJobManager::new()),
            base_domain: base_domain_from_env(),
            providers,
            domains: domains_store,
            certs,
            sso,
            kube,
            sso_domains,
            apps_namespace,
            ddns,
            notifications: Arc::new(crate::notifications::Manager::from_env()),
            webhook: Arc::new(crate::webhook::Manager::from_env()),
            smtp: Arc::new(crate::smtp::Manager::from_env()),
            syslog: Arc::new(crate::syslog::Manager::from_env()),
            alert_policy: Arc::new(crate::alert_policy::Store::from_env()),
            spare_autoreplace: Arc::new(crate::spare_autoreplace::Store::from_env()),
            network,
            datasets_registry,
            node_settings: node_settings.clone(),
            ai_net: crate::ai::AiNetConfig::from_env(),
            rag: Arc::new(crate::rag::RagManager::new()),
            remote_access,
            account_preferences: Arc::new(crate::account_preferences::Preferences::from_env()),
            ups: Arc::new({
                // Persist the in-progress shutdown record next to the other
                // API data, so a restart mid-outage can still restore exactly
                // what the sequence changed.
                let record_path = std::env::var("UPS_SHUTDOWN_RECORD")
                    .unwrap_or_else(|_| "/var/lib/naslos/ups-shutdown.json".to_string());
                let runtime =
                    crate::ups::Runtime::new_with_record_path(node_settings.ups(), &record_path);
                runtime.sync_settings(node_settings.ups());
                runtime
            }),
            smart_selftests: Arc::new(crate::smart_selftest_schedule::Store::from_env()),
            buddy: build_buddy_receiver(&node_settings),
            buddy_jobs: Arc::new(crate::server::buddy_send::BuddyJobManager::new()),
            buddy_schedules: {
                let store = Arc::new(crate::server::buddy_schedules::ScheduleStore::from_env());
                if let Err(e) = store.load() {
                    tracing::warn!("could not load the buddy schedule store: {e}");
                }
                store
            },
            storage_schedules: {
                let store =
                    Arc::new(crate::server::storage_schedules::StorageScheduleStore::from_env());
                if let Err(e) = store.load() {
                    tracing::warn!("could not load the storage schedule store: {e}");
                }
                store
            },
            cloud: Some(Arc::new(crate::cloud::Cloud::from_env())),
            replication_jobs: Arc::new(crate::server::replication::ReplicationJobManager::new()),
            system: crate::system::Config::from_env(),
            updates: crate::system::Checker::from_env().map(Arc::new),
            mcp: crate::mcp::McpState::from_env(),
            reporting: Arc::new(crate::reporting::Reporter::from_env()),
            setup: Arc::new(crate::server::setup::SetupState::new()?),
            share_links: Arc::new(crate::share_links::Store::from_env()),
            share_runtime: Arc::new(crate::share_links::Runtime::for_test()),
            search_runtime: Arc::new(crate::search::SearchRuntime::from_env()),
        })
    }

    /// A state for tests: explicit secret, loopback-only CIDR, no Talos/agent.
    pub fn for_test(proxy_secret: &str) -> Self {
        Self {
            proxy_secret: proxy_secret.to_string(),
            trusted_cidrs: vec![
                Cidr::parse("127.0.0.1/32").unwrap(),
                Cidr::parse("::1/128").unwrap(),
            ],
            audit: crate::audit::AuditLog::for_test(),
            metrics: Manager::new(),
            talos: None,
            agent: None,
            vmd: None,
            files: None,
            files_config_error: None,
            vms: Arc::new(crate::virt::Store::new("")),
            shares: std::sync::Mutex::new(crate::shares::Manager::new("", "/var/mnt")),
            samba_users: std::sync::Mutex::new(crate::shares::SambaUserStore::new("")),
            identity: None,
            account_guard: crate::server::account::Guard::default(),
            external_directory: crate::directory::Store::disabled(),
            charts: None,
            catalog: Arc::new(CatalogHolder::new()),
            app_manager: None,
            app_jobs: Arc::new(crate::server::app_jobs::AppJobManager::new()),
            base_domain: String::new(),
            providers: Arc::new(crate::providers::Registry::load("")),
            domains: Arc::new(crate::certs::Store::new("")),
            certs: None,
            sso: None,
            kube: None,
            sso_domains: Vec::new(),
            apps_namespace: "naslos-apps".to_string(),
            ddns: None,
            notifications: Arc::new(crate::notifications::Manager::new("")),
            webhook: Arc::new(crate::webhook::Manager::new("")),
            smtp: Arc::new(crate::smtp::Manager::new("")),
            syslog: Arc::new(crate::syslog::Manager::new("")),
            alert_policy: Arc::new(crate::alert_policy::Store::new("")),
            spare_autoreplace: Arc::new(crate::spare_autoreplace::Store::new("")),
            network: crate::network::Manager::new("", Arc::new(crate::network::UnavailableNode)),
            datasets_registry: Arc::new(crate::datasets::Registry::new("", "")),
            node_settings: Arc::new(crate::node_settings::Store::new("")),
            ai_net: crate::ai::AiNetConfig {
                private_cidrs: Vec::new(),
                cluster_cidrs: crate::cloud::net::parse_cidr_list("10.244.0.0/16,10.96.0.0/12")
                    .unwrap_or_default(),
                app_namespaces: vec!["naslos-apps".into(), "naslos-apps-priv".into()],
                cluster_domain: "cluster.local".into(),
                node_ip: None,
                allow_loopback_for_tests: false,
            },
            rag: Arc::new(crate::rag::RagManager::new()),
            remote_access: crate::remote_access::Manager::unavailable(),
            account_preferences: Arc::new(crate::account_preferences::Preferences::new("")),
            ups: Arc::new(crate::ups::Runtime::new(
                crate::node_settings::UpsSettings::default(),
            )),
            smart_selftests: Arc::new(crate::smart_selftest_schedule::Store::new("")),
            buddy: Arc::new(crate::server::buddy::BuddyManager::new(None)),
            buddy_jobs: Arc::new(crate::server::buddy_send::BuddyJobManager::new()),
            buddy_schedules: Arc::new(crate::server::buddy_schedules::ScheduleStore::new("")),
            storage_schedules: Arc::new(
                crate::server::storage_schedules::StorageScheduleStore::new(""),
            ),
            cloud: Some(Arc::new(crate::cloud::Cloud::for_test())),
            replication_jobs: Arc::new(crate::server::replication::ReplicationJobManager::new()),
            system: crate::system::Config::default(),
            updates: None,
            mcp: crate::mcp::McpState::for_test(),
            reporting: Arc::new(crate::reporting::Reporter::disabled()),
            setup: Arc::new(crate::server::setup::SetupState::for_test()),
            share_links: Arc::new(crate::share_links::Store::for_test()),
            share_runtime: Arc::new(crate::share_links::Runtime::for_test()),
            search_runtime: Arc::new(crate::search::SearchRuntime::for_test()),
        }
    }
}

/// Parse a comma-separated CIDR list; a bad entry is a startup error, matching
/// the Go `NewMiddleware`.
pub fn parse_cidrs(s: &str) -> Result<Vec<Cidr>, String> {
    let mut out = Vec::new();
    for raw in s.split(',') {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        match Cidr::parse(raw) {
            Some(c) => out.push(c),
            None => return Err(format!("parsing CIDR {raw:?}: invalid CIDR")),
        }
    }
    Ok(out)
}

/// Whether the user is an admin (used by handlers).
pub fn is_admin(user: &UserInfo) -> bool {
    user.is_admin()
}

/// Build the pinned official source from `SOURCES_OFFICIAL_*` (chart values).
fn official_source_from_env() -> Option<crate::chartsrepo::Source> {
    use crate::chartsrepo::{AuthType, Source};
    let url = std::env::var("SOURCES_OFFICIAL_URL").ok()?;
    if url.is_empty() {
        return None;
    }
    let name = std::env::var("SOURCES_OFFICIAL_NAME").unwrap_or_else(|_| "naslos".to_string());
    let auth = match std::env::var("SOURCES_OFFICIAL_AUTH")
        .unwrap_or_else(|_| "public".to_string())
        .as_str()
    {
        "token" => AuthType::Token,
        "ssh" => AuthType::Ssh,
        _ => AuthType::Public,
    };
    let channels = std::env::var("SOURCES_OFFICIAL_CHANNELS")
        .map(|raw| parse_channels(&raw))
        .unwrap_or_default();
    Some(Source {
        name,
        display_name: std::env::var("SOURCES_OFFICIAL_DISPLAY")
            .unwrap_or_else(|_| "NaslosCharts".to_string()),
        url,
        auth,
        credentials_secret: std::env::var("SOURCES_OFFICIAL_SECRET").unwrap_or_default(),
        channels,
        commit: std::env::var("SOURCES_OFFICIAL_COMMIT").unwrap_or_default(),
        official: true,
        ..Default::default()
    })
}

fn parse_channels(raw: &str) -> std::collections::HashMap<String, String> {
    let mut channels = std::collections::HashMap::new();
    for pair in raw.split(',').filter(|p| !p.trim().is_empty()) {
        if let Some((k, v)) = pair.split_once('=') {
            if !k.trim().is_empty() && !v.trim().is_empty() {
                channels.insert(k.trim().to_string(), v.trim().to_string());
            }
        }
    }
    channels
}

/// Build the chart-repository manager and the initial catalog snapshot.
/// Credentials come from a Kubernetes Secret in the Go server; the Rust port
/// wires a public-only provider for now (documented in the plan), so private
/// sources are added but not yet clonable.
fn build_chart_repos() -> (Option<Arc<crate::chartsrepo::Manager>>, Arc<CatalogHolder>) {
    use crate::chartsrepo::{GitCliBackend, Manager, Store, DEFAULT_TTL};

    let sources = Arc::new(Store::new(
        &std::env::var("SOURCES_CONFIG")
            .unwrap_or_else(|_| "/var/lib/naslos/sources.json".to_string()),
    ));
    if let Err(e) = sources.load() {
        tracing::warn!("could not load chart sources: {e}");
    }

    let cache_dir =
        std::env::var("CHARTS_CACHE_DIR").unwrap_or_else(|_| "/var/lib/naslos/charts".to_string());
    let ttl = std::env::var("CHARTS_TTL")
        .ok()
        .and_then(|v| parse_go_duration(&v))
        .unwrap_or(DEFAULT_TTL);
    let charts = Arc::new(Manager::new(
        sources.clone(),
        &cache_dir,
        ttl,
        None,
        Arc::new(GitCliBackend::new()),
    ));

    // Seed/refresh the official source from the chart's environment. It is
    // refreshed (not just seeded) so a release can tighten the pinned commit,
    // auth mode or channel map on an existing install without an admin edit.
    if let Some(official) = official_source_from_env() {
        let keep = sources.get(&official.name).ok().filter(|s| s.official);
        if keep.is_some() || sources.get(&official.name).is_err() {
            let mut official = official;
            if let Some(existing) = keep {
                official.last_sync = existing.last_sync;
                official.last_error = existing.last_error;
                official.added_at = existing.added_at;
            }
            if let Err(e) = charts.add_source(official) {
                tracing::warn!("could not seed the official chart source: {e}");
            }
        }
    }

    let catalog = Arc::new(CatalogHolder::new());
    catalog.store(Arc::new(build_catalog(&charts)));
    (Some(charts), catalog)
}

/// Build the catalog snapshot from every source/channel working tree.
pub fn build_catalog(charts: &crate::chartsrepo::Manager) -> crate::catalog::Catalog {
    let mut refs = Vec::new();
    for src in charts.sources() {
        for channel in src.channel_names() {
            let Ok(dir) = charts.dir(&src.name, &channel) else {
                continue;
            };
            refs.push(crate::catalog::SourceRef {
                name: src.name.clone(),
                display_name: src.display_name.clone(),
                channel,
                dir,
                official: src.official,
            });
        }
    }
    crate::catalog::Catalog::load(&refs)
}

/// Parse a Go duration string ("15m", "1h30m", "30s") into a `Duration`.
pub(crate) fn parse_go_duration(s: &str) -> Option<std::time::Duration> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let mut total = std::time::Duration::ZERO;
    let mut num = String::new();
    for ch in s.chars() {
        if ch.is_ascii_digit() || ch == '.' {
            num.push(ch);
            continue;
        }
        let value: f64 = num.parse().ok()?;
        num.clear();
        let unit = match ch {
            's' => 1.0,
            'm' => 60.0,
            'h' => 3600.0,
            _ => return None,
        };
        total += std::time::Duration::from_secs_f64(value * unit);
    }
    // Go requires a unit for every component: a trailing bare number (for
    // example "5" or "1h30") is not a valid duration.
    if !num.is_empty() {
        return None;
    }
    Some(total)
}

/// Build the installed-app manager (S4e). Routing (S5) and Service discovery
/// (kube) are wired as `None` for now, so installs record + render but do not
/// yet route; that is documented in the plan.
#[allow(clippy::too_many_arguments)]
fn build_app_manager(
    charts: &Option<Arc<crate::chartsrepo::Manager>>,
    catalog: &Arc<CatalogHolder>,
    kube: Option<&Arc<crate::kube::Client>>,
    domains: &Arc<crate::certs::Store>,
    sso_seed: &[String],
    apps_namespace: &str,
    datasets: Option<Arc<crate::datasets::Registry>>,
    ddns_store: Option<Arc<crate::ddns::Store>>,
    agent: Option<Arc<crate::agent::Client>>,
    remote_exposure: Arc<std::sync::RwLock<crate::apps::RemoteExposure>>,
) -> Option<Arc<crate::apps::Manager>> {
    let charts = charts.clone()?;
    let apps_ns = apps_namespace.to_string();
    let apps_priv_ns = std::env::var("APPS_PRIVILEGED_NAMESPACE")
        .unwrap_or_else(|_| "naslos-apps-priv".to_string());
    let base_domain = base_domain_from_env();

    let router: Option<Arc<dyn crate::apps::Router>> = kube.map(|k| {
        let domains_for_tls = domains.clone();
        let opts = crate::routing::Options {
            namespace: apps_ns.clone(),
            tls_secret: std::env::var("APPS_TLS_SECRET")
                .unwrap_or_else(|_| "naslos-apps-tls".to_string()),
            authelia_service: std::env::var("AUTHELIA_SERVICE")
                .unwrap_or_else(|_| "naslos-authelia".to_string()),
            authelia_port: std::env::var("AUTHELIA_PORT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(80),
            authelia_namespace: std::env::var("NASLOS_NAMESPACE")
                .unwrap_or_else(|_| "naslos".to_string()),
            local_only_cidr: std::env::var("EXPOSURE_LOCAL_ONLY_CIDR").unwrap_or_default(),
            netbird_cidr: std::env::var("REMOTE_ACCESS_NETBIRD_CIDRS")
                .ok()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| "100.64.0.0/10".to_string()),
            remote_exposure: Some(remote_exposure.clone()),
            // Domain wildcard Certificates are issued into the platform apps
            // namespace (the router's route namespace). The resolver therefore
            // only ever yields a Secret that already lives beside the
            // IngressRoute; app routes never copy it into an isolated app
            // namespace (R-002).
            tls_secret_for: Some(Arc::new(move |base: &str| {
                domains_for_tls
                    .get(base)
                    .map(|d| d.secret_name())
                    .unwrap_or_default()
            })),
        };
        Arc::new(crate::routing::KubeRouter::new(k.clone(), opts)) as Arc<dyn crate::apps::Router>
    });
    let discoverer: Option<Arc<dyn crate::apps::ServiceDiscoverer>> = kube.map(|k| {
        Arc::new(crate::routing::KubeDiscoverer::new(k.clone()))
            as Arc<dyn crate::apps::ServiceDiscoverer>
    });

    let base_for_sso = base_domain.clone();
    let seed = sso_seed.to_vec();
    let store = domains.clone();
    let sso_domains: Option<Arc<dyn Fn() -> Vec<String> + Send + Sync>> =
        Some(Arc::new(move || {
            let mut out = Vec::new();
            let mut seen = std::collections::HashSet::new();
            let mut add = |d: String| {
                if !d.is_empty() && seen.insert(d.clone()) {
                    out.push(d);
                }
            };
            add(base_for_sso.clone());
            for d in &seed {
                add(d.clone());
            }
            for d in store.list() {
                if d.sso {
                    add(d.base_domain);
                }
            }
            out
        }));

    let catalog_holder = catalog.clone();
    let parse_pool = |raw: String| -> Vec<String> {
        raw.split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    };
    let namespace_pool = parse_pool(std::env::var("APPS_NAMESPACE_POOL").unwrap_or_default());
    let privileged_namespace_pool =
        parse_pool(std::env::var("APPS_PRIVILEGED_NAMESPACE_POOL").unwrap_or_default());
    // The chart provisions the whole pool; `APPS_NAMESPACE_LIMIT` is only the
    // initial usable count (the owner can raise it from the UI up to the
    // provisioned count). Both live on the state volume so the choice survives
    // restarts and platform upgrades.
    let namespace_pool_limit = std::env::var("APPS_NAMESPACE_LIMIT")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok());
    let pool_settings_path = std::env::var("APPS_POOL_CONFIG")
        .unwrap_or_else(|_| "/var/lib/naslos/app-pool.json".to_string());
    let app_dns: Option<Arc<dyn crate::apps::AppDns>> = kube.map(|k| {
        Arc::new(
            crate::dnsrecords::DnsService::new(
                Some(k.clone()),
                &apps_ns,
                domains.clone(),
                ddns_store.clone(),
            )
            .with_remote_exposure(remote_exposure.clone()),
        ) as Arc<dyn crate::apps::AppDns>
    });
    let cfg = crate::apps::Config {
        store_path: std::env::var("APPS_CONFIG")
            .unwrap_or_else(|_| "/var/lib/naslos/apps.json".to_string()),
        helm: Arc::new(crate::helm::Client::new(&apps_ns)),
        helm_privileged: Some(Arc::new(crate::helm::Client::new(&apps_priv_ns))),
        privileged_namespace: apps_priv_ns,
        charts,
        catalog: Arc::new(move || catalog_holder.load()),
        router,
        discoverer,
        base_domain,
        sso_domains,
        namespace_pool,
        privileged_namespace_pool,
        namespace_pool_limit,
        pool_settings_path,
        kube: kube.cloned(),
        datasets,
        pool_provisioner_image: std::env::var("APPS_POOL_PROVISIONER_IMAGE")
            .unwrap_or_else(|_| "rancher/local-path-provisioner:v0.0.26".to_string()),
        app_dns,
        remote_exposure: Some(remote_exposure),
        agent,
    };
    match crate::apps::Manager::new(cfg) {
        Ok(m) => Some(Arc::new(m)),
        Err(e) => {
            tracing::warn!("could not load installed-app records: {e}");
            None
        }
    }
}

/// Build the dynamic-DNS manager (S5f) unless DDNS is disabled.
fn build_ddns(
    providers: &Arc<crate::providers::Registry>,
    kube: &Option<Arc<crate::kube::Client>>,
    apps_namespace: &str,
) -> Option<Arc<crate::ddns::Manager>> {
    if std::env::var("DDNS_ENABLED")
        .map(|v| v == "false")
        .unwrap_or(false)
    {
        return None;
    }
    let interval = std::env::var("DDNS_INTERVAL_SECONDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300);
    let cooldown = std::env::var("DDNS_UPDATE_COOLDOWN_SECONDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300);
    let ip_sources = crate::server::ddns::ddns_sources(
        &std::env::var("DDNS_IP_SOURCES").unwrap_or_default(),
        &std::env::var("DDNS_IP_SOURCE").unwrap_or_default(),
    );
    let ipv6_sources = crate::server::ddns::ddns_sources(
        &std::env::var("DDNS_IPV6_SOURCES").unwrap_or_default(),
        &std::env::var("DDNS_IPV6_SOURCE").unwrap_or_default(),
    );
    Some(Arc::new(crate::ddns::Manager::new(crate::ddns::Options {
        registry: providers.clone(),
        store_path: std::env::var("DDNS_CONFIG")
            .unwrap_or_else(|_| "/var/lib/naslos/ddns.json".to_string()),
        // FR-DNS-04: DDNS credentials live in the key-custody namespace, never
        // the apps namespace (untrusted charts can read every Secret there).
        keys_namespace: crate::ddns::keys_namespace(),
        apps_namespace: apps_namespace.to_string(),
        kube: kube.clone(),
        ip_sources,
        ipv6_sources,
        interval: std::time::Duration::from_secs(interval),
        cooldown: std::time::Duration::from_secs(cooldown),
    })))
}

/// Build the Buddy receiver manager from the API-owned node settings.
///
/// The chart always renders the receive plumbing, and the manager exists on
/// every install; but it starts **with no receiver**. The saved settings are a
/// hint, not proof: the dataset may be unmounted or the mount may not have
/// propagated, and `Store::put_chunk_within` creates directories on push. A
/// peer must therefore get `503` until the startup reconciler has validated the
/// saved dataset through the agent (or a PUT has). Publishing a receiver here
/// from the file would open that window. The old `BUDDY_RECEIVE_PATH` env
/// fallback is deliberately gone (SEC-2026-C10): there is no path until the
/// operator chose a dataset.
fn build_buddy_receiver(
    settings: &crate::node_settings::Store,
) -> Arc<crate::server::buddy::BuddyManager> {
    if settings.buddy().receive_enabled {
        tracing::info!(
            "buddy receive is enabled in node settings; waiting for agent validation before serving peers"
        );
    }
    Arc::new(crate::server::buddy::BuddyManager::new(None))
}

/// The primary domain, from `NASLOS_DOMAIN` (the chart) or `BASE_DOMAIN` (dev).
pub fn base_domain_from_env() -> String {
    std::env::var("NASLOS_DOMAIN")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            std::env::var("BASE_DOMAIN")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{build_buddy_receiver, parse_channels, parse_go_duration};

    #[test]
    fn startup_does_not_publish_a_saved_receiver_before_agent_validation() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::node_settings::Store::with_roots(
            dir.path().join("node-settings.json").to_str().unwrap(),
            "/var/mnt",
            "/pools",
        );
        store
            .update_buddy(crate::node_settings::BuddySettings {
                receive_enabled: true,
                receive_dataset: "tank/naslos-buddy".into(),
                receive_host_path: "/var/mnt/tank/naslos-buddy".into(),
                receive_path: "/pools/tank/naslos-buddy".into(),
            })
            .unwrap();
        let manager = build_buddy_receiver(&store);
        assert!(
            !manager.is_configured(),
            "a saved receive must answer 503 until the reconciler validates it"
        );
    }

    #[test]
    fn official_channel_mapping_is_parsed() {
        let c = parse_channels("Prod=main,Develop=dev,,bad,=x,y=");
        assert_eq!(c.get("Prod").map(String::as_str), Some("main"));
        assert_eq!(c.get("Develop").map(String::as_str), Some("dev"));
        assert_eq!(c.len(), 2);
    }

    #[test]
    fn parses_valid_go_durations() {
        use std::time::Duration;
        assert_eq!(parse_go_duration("30s"), Some(Duration::from_secs(30)));
        assert_eq!(parse_go_duration(" 15m "), Some(Duration::from_secs(900)));
        assert_eq!(parse_go_duration("1h30m"), Some(Duration::from_secs(5400)));
        assert_eq!(parse_go_duration("1.5h"), Some(Duration::from_secs(5400)));
        assert_eq!(
            parse_go_duration("2h15m30s"),
            Some(Duration::from_secs(8130))
        );
        assert_eq!(parse_go_duration("0s"), Some(Duration::ZERO));
    }

    #[test]
    fn rejects_invalid_go_durations() {
        for input in ["", "   ", "abc", "1x", "m", "1h30", "5", "-1h", "1h-30m"] {
            assert_eq!(parse_go_duration(input), None, "input {input:?}");
        }
    }
}
