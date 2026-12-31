//! naslos-api entry point (port of `api/cmd/main.go`).

use clap::Parser;
use naslos_api::server::build_router;
use naslos_api::state::AppState;
use std::sync::Arc;

/// API server configuration.
#[derive(Parser, Debug)]
#[command(name = "naslos-api", version, about = "Naslos API")]
struct Cli {
    /// HTTP listen address.
    #[arg(long, default_value = ":8080")]
    listen: String,
    /// Isolated share-link listener address (serves only `/s/*`, FR-LINK-01).
    #[arg(long, default_value = ":8081", env = "SHARE_LINKS_LISTEN")]
    share_listen: String,
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    let state = match AppState::from_env() {
        Ok(state) => Arc::new(state),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };

    // A chain that failed startup verification is degraded: reads work,
    // mutations are refused, and the operator gets one alert.
    if let Some(reason) = state.audit.degraded_reason() {
        naslos_api::audit::spawn_degraded_alert(state.clone(), reason);
    }

    // Settle the first-run setup migration seed from the agent's authoritative
    // pool list. While the agent is unavailable the API keeps the fail-safe
    // completed Advanced state and retries; it never persists completed=false.
    {
        let setup_state = state.clone();
        tokio::spawn(async move {
            naslos_api::server::setup::reconcile_startup(setup_state).await;
        });
    }

    // Background metrics collector (port of startMetricsCollector).
    let collector = state.clone();
    tokio::spawn(async move { run_metrics_collector(collector).await });

    // Per-dataset extraction/index pipeline (FR-RAG-05..15, C2): hourly
    // rescans, immediate browser-change triggers and restart resume.
    {
        let rag_state = state.clone();
        tokio::spawn(async move { naslos_api::rag::run_loop(rag_state).await });
    }

    // Historical reporting recorder (FR-RPT). It reads the latest snapshot on
    // its own cadence, so the 5-second collector never waits for disk I/O.
    if state.reporting.is_enabled() {
        let reporting_state = state.clone();
        tokio::spawn(async move { run_reporting_recorder(reporting_state).await });
    }

    // Daily release check (FR-UPD). The first check runs immediately so a
    // restarted API does not wait a full interval to offer an update.
    if state.updates.is_some() {
        let checker_state = state.clone();
        tokio::spawn(async move { run_update_checker(checker_state).await });
    }

    // Populate and keep the catalog fresh. The chart seeds the official source,
    // but a clean install used to show an empty app catalog until an admin
    // clicked Refresh (found in the 0.2.1 clean-install drill). The refresher
    // repeats at the chart cache TTL (`CHARTS_TTL`, default 15m).
    if let Some(charts) = state.charts.clone() {
        let catalog = state.catalog.clone();
        let app_manager = state.app_manager.clone();
        tokio::spawn(async move { run_catalog_refresher(charts, catalog, app_manager).await });
    }

    // ZFS/agent health watcher (notifications on transitions).
    {
        let watcher_state = state.clone();
        tokio::spawn(async move { naslos_api::health_watch::run(watcher_state).await });
    }

    // Re-evaluate locked-dataset consumers (FR-ENC-09) on a fixed interval.
    // This is the guaranteed retry behind a lock/unlock's best-effort apply:
    // a failed call there cannot leave a locked dataset exported or an app
    // routed over an empty mountpoint past the next tick.
    {
        let reconcile_state = state.clone();
        tokio::spawn(async move {
            naslos_api::server::zfs::run_key_state_reconciler(reconcile_state).await
        });
    }

    // App lifecycle jobs report a terminal failure as a `job_failure` alert
    // (FR-ALT-13). Wire the notifier once, over the shared state.
    {
        let notify_state = state.clone();
        state.app_jobs.set_notifier(std::sync::Arc::new(
            move |kind: String, subject: String, error: String| {
                let notify_state = notify_state.clone();
                Box::pin(async move {
                    notify_state
                        .notify_job_failure(&kind, &subject, &error)
                        .await;
                })
                    as std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
            },
        ));
    }

    // Daily trash (>30 day) and stale upload-part cleanup on the file broker.
    {
        let purge_state = state.clone();
        tokio::spawn(async move {
            naslos_api::server::file_api::run_trash_purge_loop(purge_state).await;
        });
    }

    // Dynamic-DNS reconcile loop (port of ddns.Manager.Start).
    if let Some(ddns) = state.ddns.clone() {
        tokio::spawn(async move { ddns.run_loop().await });
    }

    // Re-apply Traefik routing for every installed app (FR-APP-11). This was
    // never called after the Rust port, so a restart could leave an installed
    // app unrouted (SEC-2026-H9).
    if let Some(manager) = state.app_manager.clone() {
        tokio::spawn(async move {
            if let Err(e) = manager.reconcile_routes().await {
                tracing::warn!("reconciling app routes at startup: {e}");
            }
        });
    }

    // Push the rendered share configuration (including the SMB account mirror)
    // at startup. Loading the account store compacts legacy case-variant
    // entries, but the node only sees the fix after an apply.
    {
        let shares_state = state.clone();
        tokio::spawn(async move {
            // Never render "empty" state over a working node: a missing or
            // corrupt state file must not wipe the account/share mirror.
            let shares_loaded = shares_state.shares.lock().unwrap().loaded();
            let users_loaded = shares_state.samba_users.lock().unwrap().loaded();
            if !shares_loaded || !users_loaded {
                tracing::error!(
                    "skipping startup share apply: stored share/account state did not load"
                );
                return;
            }

            for attempt in 1..=5u32 {
                // Rendering without LDAP would drop naslos_admins/apps_user
                // from the extrausers group file, so wait for a live read.
                if let Some(identity) = &shares_state.identity {
                    if let Err(e) = identity.ready().await {
                        tracing::warn!(
                            "startup share apply (attempt {attempt}): LDAP not ready: {e}"
                        );
                        if attempt < 5 {
                            tokio::time::sleep(std::time::Duration::from_secs(
                                2 * u64::from(attempt),
                            ))
                            .await;
                            continue;
                        }
                        tracing::warn!("startup share apply skipped: LDAP not ready");
                        return;
                    }
                }

                match naslos_api::server::shares::apply_shares_config(&shares_state).await {
                    Ok(_) => {
                        tracing::info!("share configuration applied at startup");
                        break;
                    }
                    Err(e) if attempt < 5 => {
                        tracing::warn!("startup share apply (attempt {attempt}): {e}");
                        tokio::time::sleep(std::time::Duration::from_secs(2 * u64::from(attempt)))
                            .await;
                    }
                    Err(e) => tracing::warn!("startup share apply failed: {e}"),
                }
            }
        });
    }

    // Reconcile Authelia's SMTP notifier from the API-owned alert channel
    // settings. The chart seeds the filesystem fallback; this converges the
    // fragment after a restart or a web upgrade without any Helm value
    // (FR-IDN-22).
    {
        let notifier_state = state.clone();
        tokio::spawn(async move {
            if let Err(e) = naslos_api::authelia::reconcile_notifier(&notifier_state).await {
                tracing::warn!("startup Authelia notifier reconcile failed: {e}");
            }
        });
    }

    // Network NUT client (FR-UPS): poll the UPS, alert on transitions and run
    // the injectable shutdown sequence. A disabled setting polls nothing.
    {
        let ups_state = state.clone();
        tokio::spawn(async move { naslos_api::ups_runtime::run(ups_state).await });
    }

    // NetBird remote-access watchdog and status/alert poll (FR-NB).
    {
        let remote_state = state.clone();
        tokio::spawn(async move { naslos_api::remote_access::run(remote_state).await });
    }

    // Buddy receive is API-owned (D1): revalidate the saved dataset through the
    // agent and rebuild the receiver with the live mountpoint after a restart.
    {
        let buddy_state = state.clone();
        tokio::spawn(
            async move { naslos_api::server::buddy::reconcile_startup(buddy_state).await },
        );
    }

    // Scheduled buddy backups: catch-up + interval.
    {
        let scheduler_state = state.clone();
        tokio::spawn(async move {
            naslos_api::server::buddy_schedules::run_scheduler(scheduler_state).await
        });
    }

    // Scheduled cloud backups (FR-REP-13): catch-up + interval.
    {
        let scheduler_state = state.clone();
        tokio::spawn(
            async move { naslos_api::cloud::schedules::run_scheduler(scheduler_state).await },
        );
    }

    // Scheduled disaster-recovery config backups (FR-CFG-08): catch-up + interval.
    {
        let dr_state = state.clone();
        tokio::spawn(async move { naslos_api::dr::run_scheduler(dr_state).await });
    }

    // Scheduled storage maintenance (FR-STO-10/11): periodic snapshots with
    // retention and per-pool scrubs. Catch-up runs once at startup.
    {
        let scheduler_state = state.clone();
        tokio::spawn(async move {
            naslos_api::server::storage_schedules::run_scheduler(scheduler_state).await
        });
    }

    // Scheduled SMART self-tests (FR-DHK-07): weekly short, monthly long. It
    // catches up at most one missed occurrence and never runs while a pool
    // scrubs or resilvers.
    {
        let scheduler_state = state.clone();
        tokio::spawn(
            async move { naslos_api::smart_selftest_schedule::run(scheduler_state).await },
        );
    }

    // Virtual machines (FR-VMT): push the rendered desired state so vmd
    // reconciles after any restart. The boot push marks autostart VMs
    // desired-running (pod restart = VM restart for autostart-marked VMs,
    // docs/virtual-machines.md). Retried because vmd may still be starting
    // on a cold boot.
    {
        let vm_state = state.clone();
        tokio::spawn(async move {
            if vm_state.vmd.is_none() {
                return;
            }
            for attempt in 1..=10u32 {
                match naslos_api::server::virt::apply_config(&vm_state, true).await {
                    Ok(()) => {
                        tracing::info!("VM configuration pushed to the supervisor");
                        break;
                    }
                    Err(e) if attempt < 10 => {
                        tracing::warn!("startup VM push (attempt {attempt}): {e}");
                        tokio::time::sleep(std::time::Duration::from_secs(2 * u64::from(attempt)))
                            .await;
                    }
                    Err(e) => tracing::warn!("startup VM push skipped: {e}"),
                }
            }
        });
    }

    // VM failure/unexpected-exit notifications (FR-VMT).
    {
        let watcher_state = state.clone();
        tokio::spawn(async move { naslos_api::server::virt::run_vm_watcher(watcher_state).await });
    }

    // Public share reach (FR-LINK-02): reconcile the runtime route + CNAME at
    // startup and retry on the reconciler cadence.
    {
        let share_state = state.clone();
        tokio::spawn(async move {
            naslos_api::server::share_links::run_public_reach_reconciler(share_state).await;
        });
    }

    let app = build_router(state.clone());

    let addr = match parse_addr(&cli.listen) {
        Ok(addr) => addr,
        Err(e) => {
            eprintln!("invalid --listen {:?}: {e}", cli.listen);
            std::process::exit(1);
        }
    };
    let share_addr = match parse_addr(&cli.share_listen) {
        Ok(addr) => addr,
        Err(e) => {
            eprintln!("invalid --share-listen {:?}: {e}", cli.share_listen);
            std::process::exit(1);
        }
    };
    tracing::info!("naslos-api listening on {addr}");
    let mut server = axum_server::bind(addr);
    let builder = server.http_builder();
    let mut http1 = builder.http1();
    http1.timer(hyper_util::rt::TokioTimer::new());
    http1.header_read_timeout(std::time::Duration::from_secs(10));

    // The isolated share-link listener (FR-LINK-01/SEC-21) mounts only /s/*;
    // it has no auth middleware, no /api routes and no SPA.
    let share_app = naslos_api::server::share_links::build_share_router(state.clone());
    let mut share_server = axum_server::bind(share_addr);
    let share_builder = share_server.http_builder();
    let mut share_http1 = share_builder.http1();
    share_http1.timer(hyper_util::rt::TokioTimer::new());
    share_http1.header_read_timeout(std::time::Duration::from_secs(10));
    tracing::info!("naslos-api share listener listening on {share_addr}");
    tokio::spawn(async move {
        if let Err(e) = share_server
            .serve(share_app.into_make_service_with_connect_info::<std::net::SocketAddr>())
            .await
        {
            eprintln!("share listener error: {e}");
            std::process::exit(1);
        }
    });

    tokio::select! {
        res = server.serve(app.into_make_service_with_connect_info::<std::net::SocketAddr>()) => {
            if let Err(e) = res {
                eprintln!("server error: {e}");
                std::process::exit(1);
            }
        }
        _ = shutdown_signal() => {
            tracing::info!("Shutting down...");
        }
    }
}

/// Poll the Talos node for metrics every 5s (override with
/// METRICS_INTERVAL_SECONDS), collect immediately so the dashboard is populated
/// on first load.
async fn run_metrics_collector(state: Arc<AppState>) {
    let Some(talos) = state.talos.clone() else {
        tracing::warn!("Metrics collector disabled: no Talos client available");
        return;
    };
    let interval = std::env::var("METRICS_INTERVAL_SECONDS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|n| *n > 0)
        .map(std::time::Duration::from_secs)
        .unwrap_or(std::time::Duration::from_secs(5));

    let mut read_log = AgentReadLog::default();
    collect_once(&state, &talos, &mut read_log).await;
    tracing::info!("Metrics collector started (interval {:?})", interval);

    let mut ticker = tokio::time::interval(interval);
    ticker.tick().await;
    loop {
        ticker.tick().await;
        collect_once(&state, &talos, &mut read_log).await;
    }
}

/// Record the latest live snapshot at the reporting cadence (60 s by default).
/// The collector is untouched: a slow or broken history store only means a
/// missing point, never a delayed dashboard sample.
async fn run_reporting_recorder(state: Arc<AppState>) {
    let interval = std::env::var("REPORTING_INTERVAL_SECONDS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|n| *n > 0)
        .map(std::time::Duration::from_secs)
        .unwrap_or(std::time::Duration::from_secs(60));
    let mut ticker = tokio::time::interval(interval);
    // A slow agent must not make Burst replay several deadlines into the same
    // 60 s bucket (duplicate raw rows and inflated counts).
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticker.tick().await;
    tracing::info!(
        "Historical reporting recorder started (interval {:?})",
        interval
    );
    let disk_timeout = (interval / 2).max(std::time::Duration::from_secs(1));
    loop {
        ticker.tick().await;
        let metrics = state.metrics.get();
        if metrics.updated_at.is_none() {
            continue;
        }
        // Disk SMART values are not part of the live SystemMetrics snapshot;
        // one bounded agent read per reporting tick is enough. Cap it below the
        // cadence so a stuck agent cannot consume the next tick.
        let disk = match &state.agent {
            Some(agent) => tokio::time::timeout(disk_timeout, agent.disk_health())
                .await
                .ok()
                .and_then(Result::ok),
            None => None,
        };
        let reporter = state.reporting.clone();
        let at = chrono::Utc::now().timestamp();
        let _ =
            tokio::task::spawn_blocking(move || reporter.record(at, &metrics, disk.as_ref())).await;
    }
}

/// Refresh every chart source at the catalog TTL (`CHARTS_TTL`), rebuilding the
/// snapshot each cycle so the Installed tab sees new chart versions without a
/// manual Refresh. A failed refresh keeps the previous snapshot: `refresh_all`
/// falls back to the cached clone and the loop just tries again next cycle.
///
/// The one-time dataset-layout migration stays chained to the first cycle, so
/// it never resolves a stale catalog (it used to run right after the startup
/// refresh only).
async fn run_catalog_refresher(
    charts: std::sync::Arc<naslos_api::chartsrepo::Manager>,
    catalog: std::sync::Arc<naslos_api::state::CatalogHolder>,
    app_manager: Option<std::sync::Arc<naslos_api::apps::Manager>>,
) {
    let mut first = true;
    let mut last_error: Option<String> = None;
    loop {
        match charts.refresh_all().await {
            Ok(()) => {
                if last_error.take().is_some() {
                    tracing::info!("chart catalog refresh recovered");
                }
            }
            Err(e) => {
                // An unreachable remote is expected on an isolated node; log
                // when the failure changes, not every TTL.
                if last_error.as_deref() != Some(e.as_str()) {
                    tracing::warn!("chart catalog refresh: {e}");
                    last_error = Some(e);
                }
            }
        }
        catalog.store(std::sync::Arc::new(naslos_api::state::build_catalog(
            &charts,
        )));
        if let Some(manager) = &app_manager {
            // Records that failed (provider outage, transient API error) are
            // retried on the same cadence as the catalog refresh.
            manager.reconcile_dns_errors().await;
            // Image digests move independently of chart versions; refresh the
            // drift snapshot so the Installed tab can offer an update.
            manager.refresh_image_updates().await;
        }
        if first {
            first = false;
            if let Some(manager) = &app_manager {
                if let Err(e) = manager.migrate_dataset_layout(None).await {
                    tracing::warn!("dataset layout migration: {e}");
                }
            }
        }
        tokio::time::sleep(charts.ttl()).await;
    }
}

/// Check for a newer release immediately, then every `SYSTEM_UPDATES_INTERVAL_HOURS`.
async fn run_update_checker(state: Arc<AppState>) {
    let Some(checker) = state.updates.clone() else {
        return;
    };
    let mut ticker = tokio::time::interval(checker.interval());
    ticker.tick().await;
    loop {
        let talos = match &state.talos {
            Some(talos) => talos.get_version().await.unwrap_or_default(),
            None => String::new(),
        };
        let kubernetes = match &state.kube {
            Some(kube) => kube.server_version().await.unwrap_or_default(),
            None => String::new(),
        };
        let check = checker.check(&talos, &kubernetes).await;
        if !check.error.is_empty() {
            tracing::warn!("update check: {}", check.error);
        } else if let Some(candidate) = &check.available {
            tracing::info!("update available: {}", candidate.version);
        } else if !check.blocked.is_empty() {
            tracing::info!("no eligible update: {}", check.blocked);
        }
        ticker.tick().await;
    }
}

async fn collect_once(
    state: &AppState,
    talos: &naslos_api::talos::TalosClient,
    read_log: &mut AgentReadLog,
) {
    let mut tm = talos.get_system_metrics().await;
    // The host filesystem's usage is only visible from the agent (the CLI's
    // `mountstatus` has no size/available); the Go API used the Talos Mounts API.
    if let Some(agent) = &state.agent {
        if let Ok(d) = agent.get_disk_usage().await {
            tm.disk = naslos_api::metrics::DiskMetrics {
                total: d.total,
                used: d.used,
                free: d.free,
                usage_percent: d.usage_percent,
            };
        }
        // The dashboard's `zfs.pools` was never populated after the Rust port
        // (SEC-2026-H7); the agent has the live pool list.
        if let Ok(pools) = agent.list_pools().await {
            tm.zfs.pools = Some(
                pools
                    .into_iter()
                    .map(|p| {
                        let size = naslos_api::metrics::parse_zfs_size(&p.size).unwrap_or(0);
                        let alloc = naslos_api::metrics::parse_zfs_size(&p.alloc).unwrap_or(0);
                        let free = naslos_api::metrics::parse_zfs_size(&p.free).unwrap_or(0);
                        let usage_percent = if size > 0 {
                            (alloc as f64 / size as f64) * 100.0
                        } else {
                            0.0
                        };
                        naslos_api::metrics::PoolMetrics {
                            name: p.name,
                            size,
                            alloc,
                            free,
                            usage_percent,
                            health: p.health,
                            fragmentation_percent: p.fragmentation_percent,
                        }
                    })
                    .collect(),
            );
        }
        // Locked encrypted datasets drive the dashboard "N datasets locked"
        // banner (FR-ENC-09). `tm` is rebuilt from scratch each collection, so
        // an agent error must explicitly carry the previous list over:
        // otherwise the banner silently vanishes on a transient read failure
        // even though the datasets are still locked.
        let previous = state.metrics.get().zfs.locked_datasets;
        let read = agent.list_datasets().await;
        read_log.record(&read);
        tm.zfs.locked_datasets = carry_locked_datasets(read, previous);
    }
    state.metrics.update(tm);
}

/// Tracks the last locked-dataset read outcome so a sustained agent outage
/// warns once on the transition instead of every metrics tick (every 5 s).
#[derive(Default)]
struct AgentReadLog {
    last_error: Option<String>,
}

impl AgentReadLog {
    /// Record one read outcome. Returns whether a warning was emitted, so the
    /// caller (and the tests) can tell a fresh failure from a repeat.
    fn record(
        &mut self,
        read: &Result<Vec<naslos_api::agent::Dataset>, naslos_api::agent::AgentError>,
    ) -> bool {
        match read {
            Ok(_) => {
                if let Some(previous) = self.last_error.take() {
                    tracing::info!(
                        "locked-dataset state refresh recovered (last error: {previous})"
                    );
                }
                false
            }
            Err(e) => {
                let message = e.to_string();
                if self.last_error.as_deref() == Some(message.as_str()) {
                    return false;
                }
                tracing::warn!(
                    "could not refresh locked-dataset state; keeping the last known list: {e}"
                );
                self.last_error = Some(message);
                true
            }
        }
    }
}

/// The dashboard's locked-dataset list for this collection: the freshly read
/// set on success, or the last known list when the read failed (FR-ENC-09).
/// A transient agent error must not make the banner vanish while datasets are
/// still locked.
fn carry_locked_datasets(
    read: Result<Vec<naslos_api::agent::Dataset>, naslos_api::agent::AgentError>,
    previous: Vec<naslos_api::dataset_encryption::LockedDataset>,
) -> Vec<naslos_api::dataset_encryption::LockedDataset> {
    match read {
        Ok(datasets) => naslos_api::dataset_encryption::locked_datasets(&datasets),
        Err(_) => previous,
    }
}

/// Parse `--listen`. `:8080` means every interface (the in-cluster Service
/// needs that); anything else must parse exactly. A typo must not silently
/// widen the bind to 0.0.0.0.
fn parse_addr(addr: &str) -> Result<std::net::SocketAddr, String> {
    let normalized = match addr.strip_prefix(':') {
        Some(rest) => format!("0.0.0.0:{rest}"),
        None => addr.to_string(),
    };
    normalized.parse().map_err(|e| format!("{e}"))
}

async fn shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = match signal(SignalKind::terminate()) {
        Ok(s) => s,
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
            return;
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

#[cfg(test)]
mod tests {
    use super::{carry_locked_datasets, AgentReadLog};
    use naslos_api::agent::AgentError;
    use naslos_api::dataset_encryption::LockedDataset;

    fn locked(name: &str) -> LockedDataset {
        LockedDataset {
            name: name.into(),
            mountpoint: format!("/var/mnt/{name}"),
            encryption_root: name.into(),
        }
    }

    #[test]
    fn a_successful_read_recomputes_the_locked_list() {
        let dataset = naslos_api::agent::Dataset {
            name: "tank/media".into(),
            mountpoint: "/var/mnt/tank/media".into(),
            encryption: "aes-256-gcm".into(),
            keystatus: "unavailable".into(),
            encryption_root: "tank/media".into(),
            ..Default::default()
        };
        let list = carry_locked_datasets(Ok(vec![dataset]), vec![locked("stale")]);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "tank/media");
    }

    #[test]
    fn a_failed_read_keeps_the_last_known_locked_list() {
        let previous = vec![locked("tank/media")];
        let list = carry_locked_datasets(
            Err(AgentError {
                status: 0,
                message: "connection refused".into(),
            }),
            previous.clone(),
        );
        assert_eq!(list, previous, "the banner must not vanish on a blip");
    }

    #[test]
    fn a_sustained_agent_failure_warns_only_on_the_transition() {
        let mut log = AgentReadLog::default();
        let down = || {
            Err(AgentError {
                status: 0,
                message: "connection refused".into(),
            })
        };
        assert!(log.record(&down()), "the first failure is a transition");
        assert!(
            !log.record(&down()),
            "a second identical failure must not warn again"
        );
        assert!(!log.record(&down()), "a sustained outage must stay quiet");
        // Recovery clears the state, so a later failure is a new transition.
        let up = Ok(vec![naslos_api::agent::Dataset::default()]);
        assert!(!log.record(&up), "recovery is logged at info, not warn");
        assert!(
            log.record(&down()),
            "a new outage after recovery warns again"
        );
    }
}
