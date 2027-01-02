//! Periodic ZFS/agent health watcher (restores the Go `startHealthWatcher`
//! behaviour lost in the Rust port, SEC-2026-H6).
//!
//! It notifies only on transitions: a pool that stays degraded does not spam
//! ntfy every minute, and a pool that recovers can notify again on the next
//! failure.

use crate::agent::{Dataset, DiskHealthReport, Pool, SmartInfo};
use crate::alert_policy::{
    capacity_step, config_backup_step, quota_step, scrub_error_detail, CapacityLevel, FiredState,
    Policy, CONFIG_BACKUP_FAILURE_THRESHOLD,
};
use crate::notifications::{
    Notification, EVENT_BACKUP_FAILURE, EVENT_CAPACITY, EVENT_CERT_EXPIRING,
    EVENT_CERT_RENEWAL_FAILED, EVENT_DISK_FAILURE, EVENT_QUOTA, EVENT_SCRUB_ERROR,
    EVENT_SMART_SELFTEST_FAILED, EVENT_ZFS_HEALTH, SEVERITY_CRITICAL, SEVERITY_ERROR,
    SEVERITY_WARNING,
};
use crate::state::AppState;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

/// Whether a zpool health string is not fully healthy.
pub fn is_unhealthy(health: &str) -> bool {
    let h = health.trim().to_ascii_uppercase();
    !(h.is_empty() || h == "ONLINE" || h.starts_with("ONLINE ("))
}

/// One transition-tracked disk alert.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskAlert {
    pub key: String,
    pub event: &'static str,
    pub severity: &'static str,
    pub title: String,
    pub message: String,
}

fn threshold_from_env(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(default)
}

fn disk_health_enabled() -> bool {
    std::env::var("DISK_HEALTH_ENABLED")
        .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no"))
        .unwrap_or(true)
}

/// Turn the current per-disk report into alerts. Pure so the transition rules
/// (including the threshold boundaries) are unit-tested without an agent.
pub fn disk_alerts(
    report: &DiskHealthReport,
    temperature_c: u64,
    wear_percent: u64,
) -> Vec<DiskAlert> {
    let mut alerts = Vec::new();
    for disk in &report.disks {
        let device = &disk.device;
        let smart: &SmartInfo = &disk.smart;

        if smart.available && smart.health.eq_ignore_ascii_case("FAILED") {
            alerts.push(DiskAlert {
                key: format!("disk:{device}:smart"),
                event: EVENT_DISK_FAILURE,
                severity: SEVERITY_ERROR,
                title: format!("Disk {device} SMART health FAILED"),
                message: format!(
                    "SMART reports disk {device} as failing. Replace it and resilver the pool."
                ),
            });
        }
        if smart.available {
            if let Some(temp) = smart.temperature_c {
                if temp > 0 && temp as u64 > temperature_c {
                    alerts.push(DiskAlert {
                        key: format!("disk:{device}:temperature"),
                        event: EVENT_ZFS_HEALTH,
                        severity: SEVERITY_WARNING,
                        title: format!("Disk {device} is at {temp}°C"),
                        message: format!(
                            "Disk {device} is above the {temperature_c}°C warning threshold. Check airflow and the disk."
                        ),
                    });
                }
            }
            if let Some(wear) = smart.wear_percent {
                if wear as u64 >= wear_percent {
                    alerts.push(DiskAlert {
                        key: format!("disk:{device}:wear"),
                        event: EVENT_ZFS_HEALTH,
                        severity: SEVERITY_WARNING,
                        title: format!("Disk {device} wear is {wear}%"),
                        message: format!(
                            "Disk {device} has reached the {wear_percent}% wear warning threshold; plan a replacement."
                        ),
                    });
                }
            }
        }
        if let Some(zfs) = &disk.zfs {
            let state = zfs.state.to_ascii_uppercase();
            let (event, severity) = if state.contains("FAULTED")
                || state.contains("OFFLINE")
                || state.contains("UNAVAIL")
                || state.contains("REMOVED")
            {
                (EVENT_DISK_FAILURE, SEVERITY_ERROR)
            } else if state.contains("DEGRADED") {
                (EVENT_ZFS_HEALTH, SEVERITY_WARNING)
            } else {
                continue;
            };
            alerts.push(DiskAlert {
                key: format!("disk:{device}:zfs"),
                event,
                severity,
                title: format!("Disk {device} is {state} in pool {}", zfs.pool),
                message: format!(
                    "ZFS reports /dev/{} ({}) as {} in pool {} (vdev {}). Check `zpool status {}`.",
                    device.trim_start_matches("/dev/"),
                    zfs.vdev,
                    state,
                    zfs.pool,
                    zfs.vdev,
                    zfs.pool
                ),
            });
        }
    }
    alerts
}

fn pool_event(health: &str) -> (&'static str, &'static str) {
    let h = health.to_ascii_uppercase();
    if h.contains("FAULTED")
        || h.contains("OFFLINE")
        || h.contains("UNAVAIL")
        || h.contains("REMOVED")
    {
        (EVENT_DISK_FAILURE, SEVERITY_ERROR)
    } else {
        (EVENT_ZFS_HEALTH, SEVERITY_WARNING)
    }
}

/// One capacity/quota/scrub alert produced by a policy evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyAlert {
    pub key: String,
    pub event: &'static str,
    pub severity: &'static str,
    pub title: String,
    pub message: String,
}

/// A pool's used percentage from its human-readable `size`/`alloc` strings.
/// `None` when either value is unparseable or the pool reports no size.
pub fn pool_usage_percent(pool: &Pool) -> Option<f64> {
    let size = crate::metrics::parse_zfs_size(&pool.size)?;
    if size == 0 {
        return None;
    }
    let alloc = crate::metrics::parse_zfs_size(&pool.alloc)?;
    Some(alloc as f64 / size as f64 * 100.0)
}

/// Evaluate every pool's usage, returning the alerts to emit and the fired
/// state to persist. Pure: the transition rules are unit-tested.
pub fn capacity_evaluation(
    pools: &[Pool],
    policy: &Policy,
    fired: &FiredState,
) -> (Vec<PolicyAlert>, FiredState) {
    let mut next = fired.clone();
    let mut alerts = Vec::new();
    if !policy.enabled {
        return (alerts, next);
    }
    let live: HashSet<&str> = pools.iter().map(|p| p.name.as_str()).collect();
    // Drop latches for pools that no longer exist.
    next.capacity.retain(|key, _| {
        key.strip_prefix("pool:")
            .map(|p| live.contains(p))
            .unwrap_or(false)
    });
    for pool in pools {
        let Some(usage) = pool_usage_percent(pool) else {
            continue;
        };
        let key = format!("pool:{}", pool.name);
        let latched = next.capacity.get(&key).copied().unwrap_or(0);
        let step = capacity_step(
            usage,
            policy.pool_thresholds(),
            latched,
            policy.rearm_margin_percent,
        );
        if step.latched == CapacityLevel::None {
            next.capacity.remove(&key);
        } else {
            next.capacity.insert(key.clone(), step.latched.as_u8());
        }
        if let Some(level) = step.alert {
            let threshold = policy.pool_thresholds()[level.as_u8() as usize - 1];
            alerts.push(PolicyAlert {
                key,
                event: EVENT_CAPACITY,
                severity: level.severity(),
                title: format!("ZFS pool {} is {:.0}% full", pool.name, usage),
                message: format!(
                    "Pool {} has reached the {}% capacity threshold ({:.1}% used). Free space or add capacity; it will alert again only after dropping below {}%.",
                    pool.name,
                    threshold,
                    usage,
                    threshold.saturating_sub(policy.rearm_margin_percent)
                ),
            });
        }
    }
    (alerts, next)
}

/// The effective quota for a dataset and the bytes it is measured against:
/// `quota` compares against the snapshot-inclusive `used`, while `refquota`
/// compares against the dataset's own `referenced` bytes (excluding snapshots
/// and children), which the agent now always exposes (FR-ALT-11). A `quota`
/// wins when both are set, matching ZFS enforcement.
fn dataset_quota(dataset: &Dataset) -> Option<(u64, u64)> {
    if let Some(quota) = dataset.quota_bytes {
        return Some((dataset.used_bytes.max(0) as u64, quota));
    }
    dataset
        .refquota_bytes
        .map(|refquota| (dataset.referenced_bytes.max(0) as u64, refquota))
}

/// Evaluate dataset near-full quotas, returning alerts and the fired state.
pub fn quota_evaluation(
    datasets: &[Dataset],
    policy: &Policy,
    fired: &FiredState,
) -> (Vec<PolicyAlert>, FiredState) {
    let mut next = fired.clone();
    let mut alerts = Vec::new();
    if !policy.enabled {
        return (alerts, next);
    }
    let live: HashSet<&str> = datasets.iter().map(|d| d.name.as_str()).collect();
    next.quota.retain(|key, _| {
        key.strip_prefix("dataset:")
            .map(|d| live.contains(d))
            .unwrap_or(false)
    });
    for dataset in datasets {
        let key = format!("dataset:{}", dataset.name);
        match dataset_quota(dataset) {
            Some((used, quota)) => {
                let was_fired = next.quota.get(&key).copied().unwrap_or(false);
                let step = quota_step(
                    used,
                    quota,
                    policy.quota_percent,
                    policy.rearm_margin_percent,
                    was_fired,
                );
                if step.fired {
                    next.quota.insert(key.clone(), true);
                } else {
                    next.quota.remove(&key);
                }
                if step.alert {
                    let percent = used as f64 / quota as f64 * 100.0;
                    alerts.push(PolicyAlert {
                        key,
                        event: EVENT_QUOTA,
                        severity: SEVERITY_WARNING,
                        title: format!("Dataset {} quota is {:.0}% full", dataset.name, percent),
                        message: format!(
                            "Dataset {} has used {:.1}% of its {}-byte quota. Delete data or raise the quota; it will alert again only after dropping below {}%.",
                            dataset.name,
                            percent,
                            quota,
                            policy.quota_percent.saturating_sub(policy.rearm_margin_percent)
                        ),
                    });
                }
            }
            None => {
                next.quota.remove(&key);
            }
        }
    }
    (alerts, next)
}

/// The result of evaluating one pool's scrub scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrubStep {
    /// A new scrub-error detail to alert, when it differs from the last one.
    pub alert: Option<String>,
    /// The detail to store (a clean/finished scrub stores `None`).
    pub stored: Option<String>,
}

/// Decide whether a pool's scrub scan is a new error report. A finished scrub
/// with errors alerts once per distinct detail; a clean scrub clears the latch.
pub fn scrub_step(scan: &str, previous: Option<&str>) -> ScrubStep {
    match scrub_error_detail(scan) {
        Some(detail) => {
            let alert = (previous != Some(detail.as_str())).then(|| detail.clone());
            ScrubStep {
                alert,
                stored: Some(detail),
            }
        }
        None => ScrubStep {
            alert: None,
            stored: None,
        },
    }
}

pub async fn run(state: Arc<AppState>) {
    let interval = std::env::var("HEALTH_INTERVAL_SECONDS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|n| *n > 0)
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(60));
    let mut unhealthy: HashSet<String> = HashSet::new();
    loop {
        check_once(&state, &mut unhealthy).await;
        tokio::time::sleep(interval).await;
    }
}

/// One transition-tracked certificate alert.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CertAlert {
    pub key: String,
    pub event: &'static str,
    pub severity: &'static str,
    pub title: String,
    pub message: String,
}

/// Evaluate cert-manager `Certificate` objects from a list JSON payload and
/// return active expiry or renewal-failure alerts. Pure for unit testing.
pub fn certificate_alerts(
    namespace: &str,
    certs_json: &serde_json::Value,
    now: chrono::DateTime<chrono::Utc>,
    warn_days: i64,
) -> Vec<CertAlert> {
    let Some(items) = certs_json.get("items").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut alerts = Vec::new();
    for item in items {
        let Some(name) = item.pointer("/metadata/name").and_then(|v| v.as_str()) else {
            continue;
        };
        let dns_names = item
            .pointer("/spec/dnsNames")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| name.to_string());

        if let Some(not_after_str) = item.pointer("/status/notAfter").and_then(|v| v.as_str()) {
            if let Ok(not_after) = chrono::DateTime::parse_from_rfc3339(not_after_str) {
                let not_after_utc = not_after.with_timezone(&chrono::Utc);
                let remaining = not_after_utc.signed_duration_since(now);
                if remaining <= chrono::Duration::zero() {
                    alerts.push(CertAlert {
                        key: format!("cert:{namespace}/{name}:expired"),
                        event: EVENT_CERT_EXPIRING,
                        severity: SEVERITY_CRITICAL,
                        title: format!("TLS certificate {name} has expired"),
                        message: format!(
                            "Certificate {name} ({dns_names}) expired at {not_after_str}. Check ACME / cert-manager renewal status."
                        ),
                    });
                } else if remaining.num_days() < warn_days {
                    let days = remaining.num_days();
                    let severity = if days <= 3 {
                        SEVERITY_ERROR
                    } else {
                        SEVERITY_WARNING
                    };
                    alerts.push(CertAlert {
                        key: format!("cert:{namespace}/{name}:expiring:{severity}"),
                        event: EVENT_CERT_EXPIRING,
                        severity,
                        title: format!("TLS certificate {name} expires in {days} day(s)"),
                        message: format!(
                            "Certificate {name} ({dns_names}) expires at {not_after_str} (threshold: {warn_days} days)."
                        ),
                    });
                }
            }
        }

        let ready_false = item
            .pointer("/status/conditions")
            .and_then(|v| v.as_array())
            .and_then(|conds| {
                conds.iter().find(|c| {
                    c.get("type").and_then(|v| v.as_str()) == Some("Ready")
                        && c.get("status").and_then(|v| v.as_str()) == Some("False")
                })
            });
        if let Some(cond) = ready_false {
            let reason = cond
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("NotReady");
            let msg = cond
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("Certificate is not ready");
            alerts.push(CertAlert {
                key: format!("cert:{namespace}/{name}:renewal"),
                event: EVENT_CERT_RENEWAL_FAILED,
                severity: SEVERITY_ERROR,
                title: format!("TLS certificate {name} is not ready ({reason})"),
                message: format!("Certificate {name} ({dns_names}): {msg}"),
            });
        } else if let Some(attempts) = item
            .pointer("/status/failedIssuanceAttempts")
            .and_then(|v| v.as_u64())
            .filter(|n| *n > 0)
        {
            alerts.push(CertAlert {
                key: format!("cert:{namespace}/{name}:renewal"),
                event: EVENT_CERT_RENEWAL_FAILED,
                severity: SEVERITY_WARNING,
                title: format!("TLS certificate {name} renewal failed ({attempts} attempt(s))"),
                message: format!(
                    "ACME renewal for {name} ({dns_names}) has {attempts} failed issuance attempt(s)."
                ),
            });
        }
    }
    alerts
}

async fn evaluate_certificates(state: &AppState, unhealthy: &mut HashSet<String>) {
    let Some(kube) = &state.kube else {
        return;
    };
    let warn_days = threshold_from_env("CERT_EXPIRY_WARN_DAYS", 14) as i64;
    let now = chrono::Utc::now();
    // Naslos manages ACME Certificates in `state.apps_namespace` (where the API
    // ServiceAccount has RBAC to read cert-manager Certificate resources).
    let ns = state.apps_namespace.as_str();
    let Ok(list) = kube
        .list_json("certificates.cert-manager.io", ns, None)
        .await
    else {
        return;
    };
    let mut active_keys = HashSet::new();
    for alert in certificate_alerts(ns, &list, now, warn_days) {
        active_keys.insert(alert.key.clone());
        if unhealthy.insert(alert.key) {
            send(
                state,
                alert.event,
                &alert.title,
                &alert.message,
                alert.severity,
            )
            .await;
        }
    }
    let ns_prefix = format!("cert:{ns}/");
    unhealthy.retain(|k| !k.starts_with(&ns_prefix) || active_keys.contains(k));
}

/// One poll. Public for the transition tests.
pub async fn check_once(state: &AppState, unhealthy: &mut HashSet<String>) {
    // Config-backup and certificate alerting are independent of the agent poll.
    evaluate_config_backup(state).await;
    evaluate_certificates(state, unhealthy).await;
    let Some(agent) = &state.agent else {
        return;
    };
    match agent.list_pools().await {
        Err(e) => {
            if unhealthy.insert("agent".to_string()) {
                send(
                    state,
                    EVENT_ZFS_HEALTH,
                    "Naslos agent unreachable",
                    &format!("The agent API failed: {e}"),
                    SEVERITY_CRITICAL,
                )
                .await;
            }
        }
        Ok(pools) => {
            if unhealthy.remove("agent") {
                send(
                    state,
                    EVENT_ZFS_HEALTH,
                    "Naslos agent reachable again",
                    "The agent API is answering again.",
                    SEVERITY_WARNING,
                )
                .await;
            }
            let live: HashSet<String> = pools.iter().map(|p| format!("pool:{}", p.name)).collect();
            unhealthy.retain(|k| !k.starts_with("pool:") || live.contains(k));
            for pool in &pools {
                let key = format!("pool:{}", pool.name);
                if is_unhealthy(&pool.health) {
                    if unhealthy.insert(key) {
                        let (event, severity) = pool_event(&pool.health);
                        send(
                            state,
                            event,
                            &format!("ZFS pool {} is {}", pool.name, pool.health),
                            &format!(
                                "Pool {} reports health {}. Check `zpool status {}`.",
                                pool.name, pool.health, pool.name
                            ),
                            severity,
                        )
                        .await;
                    }
                } else {
                    unhealthy.remove(&key);
                }
            }
            evaluate_capacity(state, &pools).await;
            evaluate_scrubs(state, &pools).await;
            evaluate_spare_autoreplace(state, &pools).await;
            evaluate_quotas(state).await;
            evaluate_smart_selftests(state).await;
        }
    }

    if !disk_health_enabled() {
        unhealthy.retain(|key| !key.starts_with("disk:"));
        return;
    }
    let Ok(report) = agent.disk_health().await else {
        // An older agent (404) or a transient failure: the pool watcher above
        // already owns the agent-unreachable alert, and stale disk keys must
        // not be cleared on a failed poll.
        return;
    };
    let temperature = threshold_from_env("DISK_HEALTH_TEMPERATURE_C", 55);
    let wear = threshold_from_env("DISK_HEALTH_WEAR_PERCENT", 80);
    let alerts = disk_alerts(&report, temperature, wear);
    let live: HashSet<String> = alerts.iter().map(|a| a.key.clone()).collect();
    let present: HashSet<String> = report.disks.iter().map(|d| d.device.clone()).collect();

    let recovered: Vec<String> = unhealthy
        .iter()
        .filter(|key| {
            if !key.starts_with("disk:") || live.contains(*key) {
                return false;
            }
            // A removed disk must not produce a recovery notification.
            key.split(':')
                .nth(1)
                .map(|device| present.contains(device))
                .unwrap_or(false)
        })
        .cloned()
        .collect();
    for key in recovered {
        unhealthy.remove(&key);
        let device = key.split(':').nth(1).unwrap_or("disk");
        send(
            state,
            EVENT_ZFS_HEALTH,
            &format!("Disk {device} health recovered"),
            &format!("The previous disk health alert for {device} has cleared."),
            SEVERITY_WARNING,
        )
        .await;
    }
    // Drop keys for disks that disappeared without a recovery notice.
    unhealthy.retain(|key| {
        if !key.starts_with("disk:") {
            return true;
        }
        live.contains(key)
            || key
                .split(':')
                .nth(1)
                .map(|device| present.contains(device))
                .unwrap_or(false)
    });

    for alert in alerts {
        if unhealthy.insert(alert.key) {
            send(
                state,
                alert.event,
                &alert.title,
                &alert.message,
                alert.severity,
            )
            .await;
        }
    }
}

/// Whether the recorded last run is a *scheduled* failure that should advance
/// the consecutive-failure hysteresis. A manual run never counts, so a user
/// retry cannot impersonate a scheduled failure (FR-CFG-08).
fn scheduled_backup_failed(dr: &crate::node_settings::DrSettings) -> bool {
    dr.last_result == "failed" && !dr.last_manual
}

/// Evaluate the scheduled config-backup latch from a recorded run. Returns
/// `None` when there is nothing to evaluate (disabled, no run yet, or the last
/// run was manual), so a manual "Back up now" is entirely neutral: it neither
/// counts as a failure nor resets the counter / clears a latch. Only a
/// successful *scheduled* run re-arms.
fn scheduled_backup_step(
    dr: &crate::node_settings::DrSettings,
    previous: &crate::alert_policy::ConfigBackupFired,
    threshold: u32,
) -> Option<crate::alert_policy::ConfigBackupStep> {
    if !dr.enabled || dr.last_run.is_none() || dr.last_manual {
        return None;
    }
    Some(config_backup_step(
        scheduled_backup_failed(dr),
        dr.last_run,
        previous,
        threshold,
    ))
}

/// Evaluate the scheduled config backup latch (FR-CFG-08). A run's outcome is
/// recorded in the node settings by the DR scheduler; this reads the last run
/// and raises one alert after the hysteresis threshold, so a single transient
/// failure (a receiver briefly unreachable) does not page the operator.
async fn evaluate_config_backup(state: &AppState) {
    let dr = state.node_settings.dr();
    let previous = state.alert_policy.fired().config_backup;
    let Some(step) = scheduled_backup_step(&dr, &previous, CONFIG_BACKUP_FAILURE_THRESHOLD) else {
        return;
    };
    if step.next != previous {
        if let Err(e) = state.alert_policy.set_config_backup(step.next) {
            tracing::warn!("could not persist the config backup latch: {e}");
        }
    }
    if step.alert {
        send(
            state,
            EVENT_BACKUP_FAILURE,
            "Scheduled config backup failing",
            &format!(
                "The scheduled disaster-recovery config backup has failed {} consecutive times.{}",
                CONFIG_BACKUP_FAILURE_THRESHOLD,
                if dr.last_error.is_empty() {
                    String::new()
                } else {
                    format!(" Last error: {}", dr.last_error)
                }
            ),
            SEVERITY_ERROR,
        )
        .await;
    }
}

/// Send one policy alert through every configured channel.
async fn send_policy(state: &AppState, alert: &PolicyAlert) {
    send(
        state,
        alert.event,
        &alert.title,
        &alert.message,
        alert.severity,
    )
    .await;
}

/// Evaluate capacity thresholds and persist the fired state.
async fn evaluate_capacity(state: &AppState, pools: &[Pool]) {
    let policy = state.alert_policy.policy();
    let (alerts, next) = capacity_evaluation(pools, &policy, &state.alert_policy.fired());
    // Persist the latches before sending, so a crash between the two does not
    // re-alert on the next tick. A failed write is logged, not discarded: the
    // in-memory latch still holds, so the next tick does not re-alert.
    let current = state.alert_policy.fired();
    for (key, level) in &next.capacity {
        if current.capacity.get(key) != Some(level) {
            if let Err(e) = state
                .alert_policy
                .set_capacity(key, CapacityLevel::from_u8(*level))
            {
                tracing::warn!("could not persist the capacity latch for {key}: {e}");
            }
        }
    }
    for key in current.capacity.keys() {
        if !next.capacity.contains_key(key) {
            if let Err(e) = state.alert_policy.clear_capacity(key) {
                tracing::warn!("could not clear the capacity latch for {key}: {e}");
            }
        }
    }
    for alert in alerts {
        send_policy(state, &alert).await;
    }
}

/// Evaluate pool scrub results and persist the last reported error detail.
async fn evaluate_scrubs(state: &AppState, pools: &[Pool]) {
    let Some(agent) = &state.agent else {
        return;
    };
    if !state.alert_policy.policy().enabled {
        return;
    }
    for pool in pools {
        let Ok(health) = agent.pool_health(&pool.name).await else {
            continue;
        };
        let key = format!("pool:{}", pool.name);
        let previous = state.alert_policy.fired().scrub.get(&key).cloned();
        let step = scrub_step(&health.scan, previous.as_deref());
        if step.stored.as_deref() != previous.as_deref() {
            if let Err(e) = state.alert_policy.set_scrub(&key, step.stored.as_deref()) {
                tracing::warn!("could not persist the scrub latch for {key}: {e}");
            }
        }
        if let Some(detail) = step.alert {
            send(
                state,
                EVENT_SCRUB_ERROR,
                &format!("ZFS pool {} scrub found errors", pool.name),
                &format!(
                    "The scrub of pool {} reported errors: {}. Check `zpool status -v {}` and replace or repair the affected disks.",
                    pool.name, detail, pool.name
                ),
                SEVERITY_ERROR,
            )
            .await;
        }
    }
}

/// Evaluate a finished SMART self-test result and alert once per failed detail
/// (FR-DHK-07). The scheduler records the outcome; this reads those outcomes
/// from the self-test store and applies the shared hysteresis, so a completed
/// failure alerts exactly once and a later pass clears the latch.
async fn evaluate_smart_selftests(state: &AppState) {
    if !state.alert_policy.policy().enabled {
        return;
    }
    for disk in state.smart_selftests.list() {
        for (kind, outcome) in [
            ("short", disk.last_short.as_ref()),
            ("long", disk.last_long.as_ref()),
        ] {
            let Some(outcome) = outcome else {
                continue;
            };
            let key = format!("{}:{}", disk.device, kind);
            let previous = state.alert_policy.fired().smart_selftest.get(&key).cloned();
            let step = crate::smart_selftest_schedule::selftest_step(outcome, previous.as_deref());
            if step.stored.as_deref() != previous.as_deref() {
                if let Err(e) = state
                    .alert_policy
                    .set_smart_selftest(&key, step.stored.as_deref())
                {
                    tracing::warn!("could not persist the SMART self-test latch for {key}: {e}");
                }
            }
            if let Some(detail) = step.alert {
                send(
                    state,
                    EVENT_SMART_SELFTEST_FAILED,
                    &format!("SMART {} self-test failed on {}", kind, disk.device),
                    &format!(
                        "The {} SMART self-test on {} reported a failure ({}). Back up the data and plan a disk replacement; check `smartctl -a {}`.",
                        kind, disk.device, detail, disk.device
                    ),
                    SEVERITY_ERROR,
                )
                .await;
            }
        }
    }
}

/// Write one system audit entry for a spare auto-activation attempt. The audit
/// log is best-effort here: the replacement already happened (or failed), so a
/// degraded log must not abort the watcher.
async fn audit_spare_autoreplace(
    state: &AppState,
    pool: &str,
    vdev: &crate::spare_autoreplace::FaultedLeaf,
    spare: &crate::spare_autoreplace::AvailableSpare,
    ok: bool,
    detail: &str,
) {
    let pending = crate::audit::Pending::system(
        "api",
        "zfs.spare_autoreplace",
        Some(pool.to_string()),
        serde_json::json!({
            "pool": pool,
            "vdev": vdev.name,
            "vdevGroup": vdev.vdev,
            "spare": spare.name,
            "ok": ok,
            "error": detail,
        }),
    );
    let status = if ok { 200 } else { 500 };
    if let Err(e) = state.audit.record_once_async(&pending, status).await {
        tracing::warn!("could not audit the spare auto-activation: {e}");
    }
}

/// Evaluate hot-spare auto-activation for every pool (FR-STO-13, D4).
///
/// All pools are evaluated against one state snapshot and the state is
/// persisted once per pass, so a pass over pool B never prunes pool A's
/// counters. The decision lives in [`crate::spare_autoreplace::decide`]; this
/// function also:
/// - distinguishes a genuine opt-in read (incl. a 404 from an old agent, which
///   reads OFF) from a transient failure (skip the pool, keep its counters);
/// - writes an `attempting` latch **before** the destructive replace, so a
///   crash cannot re-activate the vdev, and refuses to replace at all when the
///   latch cannot be persisted (fail closed);
/// - sends one alert and one audit entry per attempt, and never retries a
///   failed replace.
async fn evaluate_spare_autoreplace(state: &AppState, pools: &[Pool]) {
    let Some(agent) = &state.agent else {
        return;
    };
    if state.spare_autoreplace.poisoned() {
        tracing::warn!(
            "spare auto-replace state has a newer schema; skipping auto-activation this pass"
        );
        return;
    }
    let mut current = state.spare_autoreplace.state();

    // Drop state for pools that no longer exist (only from a full-pass view).
    let live: std::collections::BTreeSet<String> = pools.iter().map(|p| p.name.clone()).collect();
    let pruned = crate::spare_autoreplace::prune_missing_pools(&current, &live);
    if pruned != current {
        if let Err(e) = state.spare_autoreplace.set_state(pruned.clone()) {
            tracing::warn!("could not persist the spare auto-replace prune: {e}");
            return;
        }
        current = pruned;
    }

    for pool in pools {
        let enabled = match agent.spare_autoreplace(&pool.name).await {
            Ok(flag) => flag.enabled,
            Err(e) if e.status == 404 => {
                // An agent that predates the route: the pool is unsupported and
                // reads OFF. This is not a transient failure.
                tracing::debug!(
                    "agent has no spare-autoreplace route for pool {}; treating it as off: {e}",
                    pool.name
                );
                false
            }
            Err(e) => {
                // Transient: log it and skip the pool so its two-pass counter is
                // preserved rather than reset to "off".
                tracing::warn!(
                    "could not read the spare-autoreplace opt-in for pool {}: {e}; skipping this pass",
                    pool.name
                );
                continue;
            }
        };
        let Ok(health) = agent.pool_health(&pool.name).await else {
            continue;
        };
        let (decision, next) =
            crate::spare_autoreplace::decide(&pool.name, &health, enabled, &current);
        if next != current {
            if let Err(e) = state.spare_autoreplace.set_state(next.clone()) {
                tracing::warn!("could not persist spare auto-replace state: {e}");
                return;
            }
            current = next;
        }
        let crate::spare_autoreplace::Decision::Activate { vdev, spare } = decision else {
            continue;
        };
        // `zpool status` reports a created pool's spare by its bare node name
        // (`sdj`); the agent's replace path only accepts `/dev/...`. An
        // unusable spare name is a terminal failure: latch it and alert like a
        // rejected replace instead of skipping silently on every tick.
        let spare_path = crate::server::zfs::normalize_spare_device(&spare.name);
        let invalid_spare = if spare_path.is_none() {
            Some(format!(
                "spare device name {:?} is not a usable /dev path",
                spare.name
            ))
        } else {
            None
        };

        // Durability-before-action: persist an `attempting` latch first. If it
        // cannot be written we must NOT replace — a failure to persist would
        // otherwise retry the destructive call on the next tick.
        let attempting =
            crate::spare_autoreplace::record_attempting(&current, &pool.name, &vdev, &spare.name);
        if let Err(e) = state.spare_autoreplace.set_state(attempting.clone()) {
            tracing::warn!(
                "could not persist the spare auto-replace latch for {}: {e}; refusing to replace",
                vdev.name
            );
            continue;
        }
        current = attempting;

        let (ok, detail) = if let Some(detail) = invalid_spare {
            (false, detail)
        } else {
            let spare_path = spare_path.expect("checked above");
            let result = agent
                .replace_pool_disk(&pool.name, &vdev.name, &spare_path, false)
                .await;
            match &result {
                Ok(()) => (true, String::new()),
                Err(e) => (false, e.to_string()),
            }
        };
        let attempted = crate::spare_autoreplace::record_attempt(
            &current,
            &pool.name,
            &vdev,
            &spare.name,
            ok,
            detail.as_str(),
        );
        if let Err(e) = state.spare_autoreplace.set_state(attempted.clone()) {
            // The `attempting` latch is already durable, so the failure alert
            // still holds and the next tick will not retry.
            tracing::warn!("could not persist the spare auto-replace result latch: {e}");
        }
        current = attempted;
        audit_spare_autoreplace(state, &pool.name, &vdev, &spare, ok, &detail).await;

        let (event, severity) = (EVENT_DISK_FAILURE, SEVERITY_ERROR);
        if ok {
            send(
                state,
                event,
                &format!(
                    "ZFS pool {}: hot spare {} is replacing failed disk {}",
                    pool.name, spare.name, vdev.name
                ),
                &format!(
                    "Pool {} opted into sparing auto-activation. The faulted disk {} (vdev {}) was confirmed on two consecutive checks, and spare {} was consumed via `zpool replace`. A resilver is now running; monitor it with `zpool status {}`.",
                    pool.name, vdev.name, vdev.vdev, spare.name, pool.name
                ),
                severity,
            )
            .await;
        } else {
            send(
                state,
                event,
                &format!(
                    "ZFS pool {}: could not activate hot spare {} for {}",
                    pool.name, spare.name, vdev.name
                ),
                &format!(
                    "Pool {} tried to replace the faulted disk {} with spare {} and the command failed: {}. It will not be retried automatically; replace the disk by hand.",
                    pool.name, vdev.name, spare.name, detail
                ),
                SEVERITY_CRITICAL,
            )
            .await;
        }
    }
}

/// Evaluate dataset near-full quotas and persist the fired state.
async fn evaluate_quotas(state: &AppState) {
    let Some(agent) = &state.agent else {
        return;
    };
    let policy = state.alert_policy.policy();
    if !policy.enabled {
        return;
    }
    let Ok(datasets) = agent.list_datasets().await else {
        return;
    };
    let (alerts, next) = quota_evaluation(&datasets, &policy, &state.alert_policy.fired());
    let current = state.alert_policy.fired();
    for key in next.quota.keys() {
        if !current.quota.get(key).copied().unwrap_or(false) {
            if let Err(e) = state.alert_policy.set_quota(key, true) {
                tracing::warn!("could not persist the quota latch for {key}: {e}");
            }
        }
    }
    for key in current.quota.keys() {
        if !next.quota.contains_key(key) {
            if let Err(e) = state.alert_policy.set_quota(key, false) {
                tracing::warn!("could not clear the quota latch for {key}: {e}");
            }
        }
    }
    for alert in alerts {
        send_policy(state, &alert).await;
    }
}

async fn send(state: &AppState, event: &str, title: &str, message: &str, severity: &str) {
    let notif = Notification {
        title: title.to_string(),
        message: message.to_string(),
        severity: severity.to_string(),
        tags: vec!["floppy_disk".to_string()],
    };
    crate::webhook::deliver_logged(
        &state.notifications,
        &state.webhook,
        &state.smtp,
        &state.syslog,
        event,
        &notif,
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::{
        capacity_evaluation, disk_alerts, is_unhealthy, pool_event, pool_usage_percent,
        quota_evaluation, scrub_step,
    };
    use crate::agent::{Dataset, DiskHealth, DiskHealthReport, Pool, SmartInfo, ZfsDiskHealth};
    use crate::alert_policy::{CapacityLevel, FiredState, Policy};
    use crate::notifications::{EVENT_CAPACITY, EVENT_DISK_FAILURE, EVENT_QUOTA, EVENT_ZFS_HEALTH};

    fn pool(name: &str, size: &str, alloc: &str) -> Pool {
        Pool {
            name: name.to_string(),
            size: size.to_string(),
            alloc: alloc.to_string(),
            free: String::new(),
            health: "ONLINE".to_string(),
            ..Default::default()
        }
    }

    fn dataset(name: &str, used: i64, quota: Option<u64>) -> Dataset {
        Dataset {
            name: name.to_string(),
            used_bytes: used,
            quota_bytes: quota,
            ..Default::default()
        }
    }

    #[test]
    fn a_manual_failure_does_not_count_as_a_scheduled_failure() {
        let mut dr = crate::node_settings::DrSettings {
            enabled: true,
            last_result: "failed".to_string(),
            last_manual: true,
            ..Default::default()
        };
        assert!(
            !super::scheduled_backup_failed(&dr),
            "a manual failure must not advance the scheduled hysteresis"
        );
        dr.last_manual = false;
        assert!(
            super::scheduled_backup_failed(&dr),
            "a scheduled failure counts"
        );
        dr.last_result = "ok".to_string();
        assert!(!super::scheduled_backup_failed(&dr));
    }

    #[test]
    fn a_manual_run_is_neutral_to_the_scheduled_hysteresis() {
        use crate::alert_policy::ConfigBackupFired;
        use chrono::TimeZone;
        let run = |h| chrono::Utc.with_ymd_and_hms(2026, 1, 5, h, 0, 0).unwrap();
        let previous = ConfigBackupFired::default();

        // A manual run (either outcome) yields no step at all: it cannot count
        // nor reset, and cannot clear a latch.
        let manual = crate::node_settings::DrSettings {
            enabled: true,
            last_result: "failed".to_string(),
            last_manual: true,
            last_run: Some(run(1)),
            ..Default::default()
        };
        assert!(super::scheduled_backup_step(&manual, &previous, 2).is_none());
        // An enabled, successful *manual* run must hit the manual guard and
        // leave a latch untouched (not the enabled/last-run guard).
        let latched = ConfigBackupFired {
            last_run: Some(run(0)),
            failures: 2,
            latched: true,
        };
        let manual_ok = crate::node_settings::DrSettings {
            enabled: true,
            last_result: "ok".to_string(),
            last_manual: true,
            last_run: Some(run(5)),
            ..Default::default()
        };
        assert!(super::scheduled_backup_step(&manual_ok, &latched, 2).is_none());
        assert!(latched.latched, "the manual run did not clear the latch");
        // The same fixture marked scheduled DOES clear the latch, proving the
        // manual flag (not the enabled/last-run guard) is what made it neutral.
        let scheduled_ok = crate::node_settings::DrSettings {
            last_manual: false,
            ..manual_ok.clone()
        };
        let step = super::scheduled_backup_step(&scheduled_ok, &latched, 2)
            .expect("a scheduled success produces a step");
        assert!(!step.alert);
        assert!(!step.next.latched, "a scheduled success re-arms the latch");

        // Scheduled fail, manual fail (neutral), scheduled fail: the second
        // scheduled failure crosses the threshold and alerts, because the
        // manual run in between neither counted nor reset.
        let mut state = ConfigBackupFired::default();
        let s1 = scheduled_step_fail(run(1), &state);
        assert!(!s1.alert);
        state = s1.next;
        // Manual failure: neutral, state unchanged.
        let manual_fail = crate::node_settings::DrSettings {
            enabled: true,
            last_result: "failed".to_string(),
            last_manual: true,
            last_run: Some(run(2)),
            ..Default::default()
        };
        assert!(super::scheduled_backup_step(&manual_fail, &state, 2).is_none());
        // Scheduled failure: now the second scheduled failure -> alert.
        let s2 = scheduled_step_fail(run(3), &state);
        assert!(s2.alert, "two scheduled failures across a manual run alert");
        assert!(s2.next.latched);
    }

    fn scheduled_step_fail(
        at: chrono::DateTime<chrono::Utc>,
        previous: &crate::alert_policy::ConfigBackupFired,
    ) -> crate::alert_policy::ConfigBackupStep {
        let dr = crate::node_settings::DrSettings {
            enabled: true,
            last_result: "failed".to_string(),
            last_manual: false,
            last_run: Some(at),
            ..Default::default()
        };
        super::scheduled_backup_step(&dr, previous, 2).expect("scheduled step")
    }

    #[test]
    fn usage_percent_reads_human_sizes() {
        assert!((pool_usage_percent(&pool("tank", "100G", "80G")).unwrap() - 80.0).abs() < 0.1);
        assert!(pool_usage_percent(&pool("tank", "0", "0")).is_none());
        assert!(pool_usage_percent(&pool("tank", "-", "10G")).is_none());
    }

    #[test]
    fn capacity_crossing_alerts_once_and_rearms_with_margin() {
        let policy = Policy::default(); // 80/90/95, margin 5
        let hostile = pool("tank", "100G", "96G");
        let (alerts, next) = capacity_evaluation(
            std::slice::from_ref(&hostile),
            &policy,
            &FiredState::default(),
        );
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].event, EVENT_CAPACITY);
        assert_eq!(alerts[0].severity, "critical");
        assert_eq!(next.capacity.get("pool:tank").copied(), Some(3));

        // Still full on the next tick: no alert.
        let (alerts, next2) = capacity_evaluation(std::slice::from_ref(&hostile), &policy, &next);
        assert!(alerts.is_empty());
        assert_eq!(next2.capacity.get("pool:tank").copied(), Some(3));

        // Dropping only into the margin does not re-alert or re-arm.
        let near = pool("tank", "100G", "90G");
        let (alerts, _) = capacity_evaluation(std::slice::from_ref(&near), &policy, &next);
        assert!(alerts.is_empty());

        // A second crossing after a real recovery fires again.
        let low = pool("tank", "100G", "50G");
        let (_, recovered) = capacity_evaluation(std::slice::from_ref(&low), &policy, &next);
        assert!(!recovered.capacity.contains_key("pool:tank"));
        let (alerts, _) = capacity_evaluation(std::slice::from_ref(&hostile), &policy, &recovered);
        assert_eq!(alerts.len(), 1);
    }

    #[test]
    fn a_disabled_policy_emits_nothing() {
        let policy = Policy {
            enabled: false,
            ..Default::default()
        };
        let (alerts, _) = capacity_evaluation(
            &[pool("tank", "100G", "99G")],
            &policy,
            &FiredState::default(),
        );
        assert!(alerts.is_empty());
    }

    #[test]
    fn quota_near_full_alerts_once() {
        let policy = Policy::default(); // quota 90 %, margin 5
        let datasets = vec![dataset("tank/media", 900, Some(1000))];
        let (alerts, next) = quota_evaluation(&datasets, &policy, &FiredState::default());
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].event, EVENT_QUOTA);
        assert_eq!(next.quota.get("dataset:tank/media").copied(), Some(true));
        // Latched: no repeat.
        let (alerts, _) = quota_evaluation(&datasets, &policy, &next);
        assert!(alerts.is_empty());
        // Fully recovered clears the latch.
        let clear = vec![dataset("tank/media", 100, Some(1000))];
        let (_, cleared) = quota_evaluation(&clear, &policy, &next);
        assert!(!cleared.quota.contains_key("dataset:tank/media"));
        // No quota never alerts.
        let none = vec![dataset("tank/other", 999, None)];
        let (alerts, _) = quota_evaluation(&none, &policy, &FiredState::default());
        assert!(alerts.is_empty());
    }

    #[test]
    fn quota_uses_refquota_when_quota_is_absent() {
        let policy = Policy::default();
        let mut ds = dataset("tank/media", 950, None);
        ds.referenced_bytes = 950;
        ds.refquota_bytes = Some(1000);
        let (alerts, _) = quota_evaluation(&[ds], &policy, &FiredState::default());
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].event, EVENT_QUOTA);
    }

    #[test]
    fn refquota_compares_referenced_bytes_not_snapshot_inclusive_used() {
        // 1 TiB refquota, 10 GiB of live data, ~940 GiB of snapshots: the
        // snapshot-inclusive `used` is ~95 % of the refquota and would falsely
        // alert, so the refquota branch must measure the dataset's own
        // `referenced_bytes` instead.
        let policy = Policy::default();
        let mut ds = dataset("tank/media", 950 * (1 << 30), None);
        ds.referenced_bytes = 10 * (1 << 30);
        ds.refquota_bytes = Some(1 << 40);
        let (alerts, _) = quota_evaluation(&[ds.clone()], &policy, &FiredState::default());
        assert!(
            alerts.is_empty(),
            "snapshot space must not count for a refquota"
        );

        // Live data itself near the refquota does alert.
        let mut full = ds;
        full.referenced_bytes = 950 * (1 << 30);
        let (alerts, _) = quota_evaluation(&[full], &policy, &FiredState::default());
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].event, EVENT_QUOTA);
    }

    #[test]
    fn scrub_errors_alert_once_per_detail() {
        let clean = "scrub repaired 0B in 00:00:05 with 0 errors on Sun Jan  4 01:00:00 2026";
        let step = scrub_step(clean, None);
        assert!(step.alert.is_none());
        assert!(step.stored.is_none());

        let dirty = "scrub repaired 4K in 00:10:00 with 3 errors on Mon Jan  5 02:00:00 2026";
        let step = scrub_step(dirty, None);
        assert_eq!(step.alert.as_deref(), Some(dirty));
        assert_eq!(step.stored.as_deref(), Some(dirty));

        // Same detail again: stored, not re-alerted.
        let step = scrub_step(dirty, Some(dirty));
        assert!(step.alert.is_none());
        assert_eq!(step.stored.as_deref(), Some(dirty));

        // A clean scrub clears the latch.
        let step = scrub_step(clean, Some(dirty));
        assert!(step.alert.is_none());
        assert!(step.stored.is_none());
    }

    #[test]
    fn capacity_levels_map_to_severities() {
        assert_eq!(CapacityLevel::Warning.severity(), "warning");
        assert_eq!(CapacityLevel::Critical.severity(), "error");
        assert_eq!(CapacityLevel::Emergency.severity(), "critical");
    }

    #[test]
    fn only_online_is_healthy() {
        assert!(!is_unhealthy("ONLINE"));
        assert!(!is_unhealthy("online (no errors)"));
        assert!(!is_unhealthy(""));
        assert!(is_unhealthy("DEGRADED"));
        assert!(is_unhealthy("FAULTED"));
        assert!(is_unhealthy("UNAVAIL"));
    }

    #[test]
    fn disk_events_are_used_for_faults() {
        assert_eq!(pool_event("DEGRADED").0, EVENT_ZFS_HEALTH);
        assert_eq!(pool_event("FAULTED").0, EVENT_DISK_FAILURE);
        assert_eq!(pool_event("OFFLINE").0, EVENT_DISK_FAILURE);
    }

    fn disk(
        device: &str,
        health: &str,
        temperature_c: Option<i64>,
        wear_percent: Option<u8>,
        zfs_state: Option<&str>,
    ) -> DiskHealth {
        DiskHealth {
            device: device.to_string(),
            smart: SmartInfo {
                available: true,
                enabled: true,
                health: health.to_string(),
                temperature_c,
                wear_percent,
                ..Default::default()
            },
            zfs: zfs_state.map(|state| ZfsDiskHealth {
                pool: "tank".to_string(),
                vdev: "mirror-0".to_string(),
                state: state.to_string(),
                read_errors: 0,
                write_errors: 0,
                cksum_errors: 0,
            }),
        }
    }

    #[test]
    fn healthy_disk_has_no_alerts() {
        let report = DiskHealthReport {
            smartctl_available: true,
            disks: vec![disk(
                "/dev/sda",
                "PASSED",
                Some(34),
                Some(4),
                Some("ONLINE"),
            )],
            ..Default::default()
        };
        assert!(disk_alerts(&report, 55, 80).is_empty());
    }

    #[test]
    fn failed_smart_is_a_disk_failure() {
        let report = DiskHealthReport {
            smartctl_available: true,
            disks: vec![disk("/dev/sda", "FAILED", None, None, None)],
            ..Default::default()
        };
        let alerts = disk_alerts(&report, 55, 80);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].event, EVENT_DISK_FAILURE);
        assert_eq!(alerts[0].severity, "error");
        assert_eq!(alerts[0].key, "disk:/dev/sda:smart");
    }

    #[test]
    fn temperature_and_wear_thresholds_are_exact() {
        let at_limit = DiskHealthReport {
            smartctl_available: true,
            disks: vec![disk("/dev/sda", "PASSED", Some(55), Some(79), None)],
            ..Default::default()
        };
        assert!(disk_alerts(&at_limit, 55, 80).is_empty());

        let over_limit = DiskHealthReport {
            smartctl_available: true,
            disks: vec![disk("/dev/sda", "PASSED", Some(56), Some(80), None)],
            ..Default::default()
        };
        let alerts = disk_alerts(&over_limit, 55, 80);
        assert_eq!(alerts.len(), 2);
        assert!(alerts.iter().any(|a| a.key.ends_with(":temperature")));
        assert!(alerts.iter().any(|a| a.key.ends_with(":wear")));
        assert!(alerts.iter().all(|a| a.event == EVENT_ZFS_HEALTH));
    }

    #[test]
    fn faulted_vdev_is_a_disk_failure_and_degraded_is_a_warning() {
        let faulted = DiskHealthReport {
            smartctl_available: true,
            disks: vec![disk("/dev/sdb", "PASSED", None, None, Some("FAULTED"))],
            ..Default::default()
        };
        let alerts = disk_alerts(&faulted, 55, 80);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].event, EVENT_DISK_FAILURE);
        assert_eq!(alerts[0].severity, "error");

        let degraded = DiskHealthReport {
            smartctl_available: true,
            disks: vec![disk("/dev/sdb", "PASSED", None, None, Some("DEGRADED"))],
            ..Default::default()
        };
        let alerts = disk_alerts(&degraded, 55, 80);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].event, EVENT_ZFS_HEALTH);
        assert_eq!(alerts[0].severity, "warning");
    }

    #[test]
    fn unavailable_smart_is_not_an_alert() {
        let report = DiskHealthReport {
            smartctl_available: false,
            disks: vec![DiskHealth {
                device: "/dev/vda".to_string(),
                smart: SmartInfo {
                    available: false,
                    message: "SMART support is unavailable".to_string(),
                    ..Default::default()
                },
                zfs: None,
            }],
            ..Default::default()
        };
        assert!(disk_alerts(&report, 55, 80).is_empty());
    }

    #[test]
    fn certificate_alerts_detects_expiry_and_renewal_failures() {
        use super::certificate_alerts;
        use crate::notifications::{
            EVENT_CERT_EXPIRING, EVENT_CERT_RENEWAL_FAILED, SEVERITY_CRITICAL, SEVERITY_ERROR,
            SEVERITY_WARNING,
        };
        let now = chrono::DateTime::parse_from_rfc3339("2026-06-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let payload = serde_json::json!({
            "items": [
                {
                    "metadata": { "name": "healthy-cert" },
                    "spec": { "dnsNames": ["*.good.example"] },
                    "status": {
                        "notAfter": "2026-08-01T00:00:00Z",
                        "conditions": [{ "type": "Ready", "status": "True" }]
                    }
                },
                {
                    "metadata": { "name": "soon-cert" },
                    "spec": { "dnsNames": ["*.soon.example"] },
                    "status": {
                        "notAfter": "2026-06-10T00:00:00Z",
                        "conditions": [{ "type": "Ready", "status": "True" }]
                    }
                },
                {
                    "metadata": { "name": "expired-cert" },
                    "spec": { "dnsNames": ["*.old.example"] },
                    "status": {
                        "notAfter": "2026-05-30T00:00:00Z",
                        "conditions": [{
                            "type": "Ready",
                            "status": "False",
                            "reason": "Issuing",
                            "message": "DNS-01 challenge failed"
                        }]
                    }
                },
                {
                    "metadata": { "name": "retrying-cert" },
                    "spec": { "dnsNames": ["*.retry.example"] },
                    "status": {
                        "notAfter": "2026-07-20T00:00:00Z",
                        "failedIssuanceAttempts": 2,
                        "conditions": [{ "type": "Ready", "status": "True" }]
                    }
                }
            ]
        });

        let alerts = certificate_alerts("naslos-apps", &payload, now, 14);
        assert_eq!(alerts.len(), 4);
        assert!(alerts
            .iter()
            .any(|a| a.key == "cert:naslos-apps/soon-cert:expiring:warning"
                && a.event == EVENT_CERT_EXPIRING
                && a.severity == SEVERITY_WARNING));
        assert!(alerts
            .iter()
            .any(|a| a.key == "cert:naslos-apps/expired-cert:expired"
                && a.event == EVENT_CERT_EXPIRING
                && a.severity == SEVERITY_CRITICAL));
        assert!(alerts
            .iter()
            .any(|a| a.key == "cert:naslos-apps/expired-cert:renewal"
                && a.event == EVENT_CERT_RENEWAL_FAILED
                && a.severity == SEVERITY_ERROR));
        assert!(alerts
            .iter()
            .any(|a| a.key == "cert:naslos-apps/retrying-cert:renewal"
                && a.event == EVENT_CERT_RENEWAL_FAILED
                && a.severity == SEVERITY_WARNING));
    }
}
