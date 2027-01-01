//! Disk discovery and topology recommendation (port of
//! `api/internal/server/disks.go`).

use crate::agent::{SmartInfo, ZfsDiskHealth};
use crate::json;
use crate::state::AppState;
use crate::talos::{DiskInfo, VolumeAdvisor};
use axum::body::Body;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;

/// Virtual block devices are exposed under /dev but are not disks an operator
/// can plug in: ZFS zvols (`zd*`), loop/ram/zram, device-mapper and software
/// RAID. The disk inventory and health page must never offer them for a pool.
pub(crate) fn is_virtual_device(device: &str) -> bool {
    let name = device.strip_prefix("/dev/").unwrap_or(device);
    name.starts_with("zd")
        || name.starts_with("loop")
        || name.starts_with("ram")
        || name.starts_with("zram")
        || name.starts_with("dm-")
        || name.starts_with("md")
        || name.starts_with("sr")
}

/// Keep only disks usable for ZFS: drop virtual devices, optical drives and
/// the system disk.
fn is_real_disk(d: &crate::talos::Disk) -> bool {
    if d.system_disk || d.cdrom || is_virtual_device(&d.device_name) {
        return false;
    }
    matches!(d.disk_type.as_str(), "SSD" | "HDD" | "NVME" | "SD")
}

/// `GET /api/disks` — discovered disks, annotated with the pool that owns them.
pub async fn disks_get(State(state): State<Arc<AppState>>) -> Response {
    let Some(talos) = state.talos.clone() else {
        return json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": "Talos client not configured" }),
        );
    };
    let disks = match talos.get_discovered_volumes().await {
        Ok(d) => d,
        Err(e) => {
            return json(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({ "error": e }),
            )
        }
    };

    // Best effort for display; the destructive endpoints re-check and fail
    // closed, so an error here only means the badges are missing.
    let signatures = talos.get_discovered_signatures().await.unwrap_or_default();

    let mut in_pool: HashMap<String, String> = HashMap::new();
    if let Some(client) = state.agent.clone() {
        if let Ok(pools) = client.list_pools().await {
            for p in pools {
                for d in p.disks {
                    if let Some(whole) = super::zfs::whole_disk_path(&d) {
                        in_pool.entry(whole).or_insert_with(|| p.name.clone());
                    }
                    in_pool.insert(d, p.name.clone());
                }
            }
        }
    }

    let mut result = Vec::new();
    for d in disks.iter().filter(|d| is_real_disk(d)) {
        let mut info = serde_json::json!({
            "device": d.device_name,
            "size": d.size,
            "isSystemDisk": d.system_disk,
            "model": d.model,
            "serial": d.serial,
            "busPath": d.bus_path,
            "type": d.disk_type,
            "signatures": signatures.get(&d.device_name).cloned().unwrap_or_default(),
        });
        if let Some(pool) = in_pool.get(&d.device_name) {
            info["inPool"] = serde_json::json!(pool);
        }
        result.push(info);
    }
    json(StatusCode::OK, serde_json::Value::Array(result))
}

#[derive(Default, Deserialize)]
struct RecommendBody {
    #[serde(default)]
    disks: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SelfTestBody {
    device: String,
    /// `"short"` or `"long"`.
    kind: String,
    /// Whether a run-now test should leave a sleeping disk asleep. Defaults to
    /// the persisted node setting when absent.
    #[serde(default)]
    skip_standby: Option<bool>,
}

/// Start a SMART self-test now under the scheduler's guards. Shared by the
/// manual route and the guided setup "check drives first" step; the kind is a
/// closed enum and the device is validated by the agent, so no caller string
/// reaches `smartctl` as an option.
pub(crate) async fn start_selftest_now(
    state: &AppState,
    device: &str,
    kind: crate::agent::SelfTestKind,
    skip_standby: Option<bool>,
) -> Result<crate::agent::SelfTestStart, (StatusCode, String)> {
    let Some(agent) = state.agent.as_ref() else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "the agent is unavailable".to_string(),
        ));
    };
    let settings = state.node_settings.smart_selftests();
    let skip_standby = skip_standby.unwrap_or(settings.skip_standby);

    // No overlap: refuse when this disk already has a pending test.
    if let Some(existing) = state.smart_selftests.get(device) {
        if let Some(pending) = existing.pending {
            if !crate::smart_selftest_schedule::is_stale(&pending, chrono::Utc::now()) {
                return Err((
                    StatusCode::CONFLICT,
                    format!(
                        "a {} self-test is already running on {}",
                        pending.kind, device
                    ),
                ));
            }
        }
    }

    // No overlap even when the stored pending marker is missing (a restart, or
    // a start whose marker was lost): the device's own log is the source of
    // truth. Attempting a start here would fail AND, worse, could clear state
    // the scheduler still needs.
    if state
        .smart_selftests
        .get(device)
        .is_none_or(|e| e.pending.is_none())
    {
        if let Ok(log) = agent.self_test_log(device).await {
            if let Some(running) = crate::smart_selftest_schedule::running_kind(&log) {
                return Err((
                    StatusCode::CONFLICT,
                    format!("a {} self-test is already running on {}", running, device),
                ));
            }
        }
    }

    // No test while a pool is scrubbing/resilvering (unless the operator turned
    // the guard off), matching the scheduler.
    if settings.skip_during_scrub {
        if let Ok(pools) = agent.list_pools().await {
            let mut healths = Vec::with_capacity(pools.len());
            for pool in &pools {
                if let Ok(health) = agent.pool_health(&pool.name).await {
                    healths.push(health);
                }
            }
            if crate::smart_selftest_schedule::scrub_or_resilver_running(&healths) {
                return Err((
                    StatusCode::CONFLICT,
                    "a scrub or resilver is running; a self-test would compete for the disks"
                        .to_string(),
                ));
            }
        }
    }

    let now = chrono::Utc::now();
    // Record the disk's power-on hours at start so the result poll can tell this
    // run's log entry from a previous one.
    let start_hours = agent.disk_health().await.ok().and_then(|report| {
        report
            .disks
            .into_iter()
            .find(|d| d.device == device)
            .and_then(|d| d.smart.power_on_hours)
    });
    let mut baseline = agent.self_test_log(device).await.ok().and_then(|log| {
        crate::smart_selftest_schedule::capture_selftest_baseline(&log, kind.as_str())
    });
    let _ = state.smart_selftests.update(device, |entry| {
        entry.pending = Some(crate::smart_selftest_schedule::PendingTest {
            kind: kind.as_str().to_string(),
            started_at: now,
            start_hours,
        });
        entry.pending_baseline = baseline.clone();
    });

    match agent.start_self_test(device, kind, skip_standby).await {
        Ok(result) => {
            if result.started {
                // Lightweight post-start probe: a short test can complete
                // before the next poll, so mark `saw_in_progress` now when the
                // log already shows it running (probe errors are ignored).
                let mut saw_in_progress = baseline.as_ref().is_some_and(|b| b.saw_in_progress);
                if !saw_in_progress {
                    if let Ok(post_log) = agent.self_test_log(device).await {
                        if crate::smart_selftest_schedule::selftest_observed_in_progress(
                            &post_log,
                            kind.as_str(),
                        ) {
                            saw_in_progress = true;
                            if let Some(saved_baseline) = baseline.as_mut() {
                                saved_baseline.saw_in_progress = true;
                            }
                        }
                    }
                }
                let _ = state.smart_selftests.update(device, |entry| {
                    if kind == crate::agent::SelfTestKind::Long {
                        entry.last_long_started = Some(now);
                    } else {
                        entry.last_short_started = Some(now);
                    }
                    if saw_in_progress {
                        if let Some(saved) = entry.pending_baseline.as_mut() {
                            saved.saw_in_progress = true;
                        }
                    }
                });
            } else {
                // A refused start can still leave a test running (or one was
                // already running between our check and this call). Only clear
                // the marker when the log really shows nothing in progress.
                let (running, running_baseline) = match agent.self_test_log(device).await {
                    Ok(log) => {
                        let running = crate::smart_selftest_schedule::running_kind(&log);
                        let baseline = running.as_ref().and_then(|kind| {
                            crate::smart_selftest_schedule::capture_selftest_baseline(&log, kind)
                                .map(|mut baseline| {
                                    // Attaching to an already-running test
                                    // proves this run was observed in progress.
                                    baseline.saw_in_progress = true;
                                    baseline
                                })
                        });
                        (running, baseline)
                    }
                    Err(_) => (None, None),
                };
                let _ = state.smart_selftests.update(device, |entry| {
                    if let Some(running) = running {
                        // A different kind may already be running: record that
                        // kind on the pending marker so it matches its baseline.
                        entry.pending = Some(crate::smart_selftest_schedule::PendingTest {
                            kind: running.clone(),
                            started_at: now,
                            start_hours,
                        });
                        entry.pending_baseline = running_baseline;
                        if running == "long" {
                            entry.last_long_started = Some(now);
                        } else {
                            entry.last_short_started = Some(now);
                        }
                    } else {
                        entry.pending = None;
                        entry.pending_baseline = None;
                    }
                });
            }
            Ok(result)
        }
        Err(e) => {
            let _ = state.smart_selftests.update(device, |entry| {
                entry.pending = None;
                entry.pending_baseline = None;
            });
            Err((StatusCode::BAD_REQUEST, e.message))
        }
    }
}

/// `POST /api/disks/selftest` — run a SMART self-test now (FR-DHK-07).
///
/// This bypasses the cadence but not the safety checks: a disk mid-test is
/// refused, and a scrub/resilver block (from the node setting) is enforced. The
/// device path is validated by the agent; this handler only checks it is a
/// string it can pass through.
pub async fn disks_selftest_post(State(state): State<Arc<AppState>>, body: Body) -> Response {
    use crate::agent::SelfTestKind;

    let req: SelfTestBody = match super::zfs::read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let Some(kind) = SelfTestKind::parse(&req.kind) else {
        return json(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": "kind must be \"short\" or \"long\"" }),
        );
    };
    match start_selftest_now(&state, &req.device, kind, req.skip_standby).await {
        Ok(result) => json(
            StatusCode::OK,
            serde_json::to_value(result).unwrap_or_default(),
        ),
        Err((status, message)) => json(status, serde_json::json!({ "error": message })),
    }
}

/// `POST /api/disks/recommend` — a topology recommendation for the selection.
pub async fn disks_recommend(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: RecommendBody = match super::zfs::read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let Some(talos) = state.talos.clone() else {
        return json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": "Talos client not configured" }),
        );
    };
    let disks = match talos.get_discovered_volumes().await {
        Ok(d) => d,
        Err(e) => {
            return json(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({ "error": e }),
            )
        }
    };

    // Restrict to the user's selection when it names real disks; otherwise fall
    // back to all discovered disks.
    let selected: std::collections::HashSet<&String> = req.disks.iter().collect();
    let filtered: Vec<&crate::talos::Disk> = if selected.is_empty() {
        Vec::new()
    } else {
        disks
            .iter()
            .filter(|d| selected.contains(&d.device_name))
            .collect()
    };
    let candidates: Vec<&crate::talos::Disk> = if filtered.is_empty() {
        disks.iter().collect()
    } else {
        filtered
    };
    let real: Vec<&crate::talos::Disk> = candidates
        .iter()
        .copied()
        .filter(|d| is_real_disk(d))
        .collect();
    let candidates: Vec<&crate::talos::Disk> = if real.is_empty() { candidates } else { real };

    let infos: Vec<DiskInfo> = candidates
        .iter()
        .map(|d| DiskInfo {
            device_path: d.device_name.clone(),
            size: d.size,
            is_system_disk: d.system_disk,
            model: d.model.clone(),
            serial: d.serial.clone(),
            is_ssd: d.disk_type == "SSD" || d.disk_type == "NVME",
        })
        .collect();

    match VolumeAdvisor::recommend(&infos) {
        Ok(rec) => json(StatusCode::OK, serde_json::to_value(rec).unwrap()),
        Err(e) => json(StatusCode::BAD_REQUEST, serde_json::json!({ "error": e })),
    }
}

#[derive(Serialize)]
struct DiskHealthEntry {
    device: String,
    size: u64,
    #[serde(rename = "isSystemDisk")]
    is_system_disk: bool,
    model: String,
    serial: String,
    #[serde(rename = "busPath")]
    bus_path: String,
    #[serde(rename = "type")]
    disk_type: String,
    signatures: Vec<String>,
    #[serde(rename = "inPool", skip_serializing_if = "Option::is_none")]
    in_pool: Option<String>,
    smart: SmartInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    zfs: Option<ZfsDiskHealth>,
    /// Scheduled SMART self-test state (FR-DHK-07): last results and a running
    /// test. Absent when the scheduler has never touched this disk.
    #[serde(rename = "selfTest", skip_serializing_if = "Option::is_none")]
    self_test: Option<crate::smart_selftest_schedule::DiskState>,
}

#[derive(Serialize)]
struct DiskHealthResponse {
    #[serde(rename = "smartctlAvailable")]
    smartctl_available: bool,
    error: String,
    #[serde(rename = "temperatureWarningC")]
    temperature_warning_c: u64,
    #[serde(rename = "wearWarningPercent")]
    wear_warning_percent: u64,
    disks: Vec<DiskHealthEntry>,
}

fn threshold_from_env(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(default)
}

fn unavailable_smart(message: &str) -> SmartInfo {
    SmartInfo {
        available: false,
        message: message.to_string(),
        ..Default::default()
    }
}

/// `GET /api/disks/health` — the Talos disk inventory merged with the agent's
/// SMART and ZFS data. Both halves are best-effort: a missing Talos client or
/// an older agent leaves the other half visible instead of failing the page.
pub async fn disks_health_get(State(state): State<Arc<AppState>>) -> Response {
    let mut errors: Vec<String> = Vec::new();

    let mut signatures = HashMap::new();
    let talos_disks = match state.talos.as_ref() {
        Some(talos) => match talos.get_discovered_volumes().await {
            Ok(disks) => {
                signatures = talos.get_discovered_signatures().await.unwrap_or_default();
                disks
            }
            Err(e) => {
                errors.push(format!("Talos disk inventory: {e}"));
                Vec::new()
            }
        },
        None => {
            errors.push("Talos client not configured".to_string());
            Vec::new()
        }
    };

    let mut agent_report_ok = false;
    let report = match state.agent.as_ref() {
        Some(agent) => match agent.disk_health().await {
            Ok(report) => {
                agent_report_ok = true;
                report
            }
            Err(e) => {
                errors.push(e.message.clone());
                crate::agent::DiskHealthReport {
                    smartctl_available: false,
                    error: e.message,
                    disks: Vec::new(),
                }
            }
        },
        None => {
            errors.push("Naslos agent not configured".to_string());
            crate::agent::DiskHealthReport {
                smartctl_available: false,
                error: "Naslos agent not configured".to_string(),
                disks: Vec::new(),
            }
        }
    };

    let mut entries: std::collections::BTreeMap<String, DiskHealthEntry> = talos_disks
        .into_iter()
        .filter(|d| !d.cdrom && !is_virtual_device(&d.device_name))
        .map(|d| {
            let entry = DiskHealthEntry {
                device: d.device_name.clone(),
                size: d.size,
                is_system_disk: d.system_disk,
                model: d.model,
                serial: d.serial,
                bus_path: d.bus_path,
                disk_type: d.disk_type,
                signatures: signatures.get(&d.device_name).cloned().unwrap_or_default(),
                in_pool: None,
                smart: unavailable_smart("SMART data was not reported by the agent"),
                zfs: None,
                self_test: None,
            };
            (d.device_name, entry)
        })
        .collect();

    for disk in report.disks {
        let entry = entries
            .entry(disk.device.clone())
            .or_insert_with(|| DiskHealthEntry {
                device: disk.device.clone(),
                size: 0,
                is_system_disk: false,
                model: String::new(),
                serial: String::new(),
                bus_path: String::new(),
                disk_type: String::new(),
                signatures: Vec::new(),
                in_pool: None,
                smart: unavailable_smart("SMART data was not reported by the agent"),
                zfs: None,
                self_test: None,
            });
        entry.in_pool = disk.zfs.as_ref().map(|z| z.pool.clone());
        entry.smart = disk.smart;
        entry.zfs = disk.zfs;
    }

    // Attach the scheduled self-test state (results, running test) per disk.
    for entry in entries.values_mut() {
        entry.self_test = state.smart_selftests.get(&entry.device);
    }

    // The agent's per-disk ZFS map is the primary source. Only when a
    // non-system disk still has no membership (an older agent, or a vdev the
    // status parser skipped) ask for the pool list, so the normal new-agent
    // path does not pay for a second ZFS enumeration on every poll.
    let needs_pool_names = agent_report_ok
        && entries
            .values()
            .any(|e| !e.is_system_disk && e.zfs.is_none() && e.in_pool.is_none());
    if needs_pool_names {
        if let Some(agent) = state.agent.as_ref() {
            if let Ok(pools) = agent.list_pools().await {
                let mut owner: HashMap<String, String> = HashMap::new();
                for pool in pools {
                    for dev in pool.disks {
                        if let Some(whole) = super::zfs::whole_disk_path(&dev) {
                            owner.entry(whole).or_insert_with(|| pool.name.clone());
                        }
                        owner.entry(dev).or_insert_with(|| pool.name.clone());
                    }
                }
                for entry in entries.values_mut() {
                    if entry.zfs.is_none() && entry.in_pool.is_none() {
                        if let Some(pool) = owner.get(&entry.device) {
                            entry.in_pool = Some(pool.clone());
                        }
                    }
                }
            }
        }
    }

    let mut disks: Vec<DiskHealthEntry> = entries.into_values().collect();
    disks.sort_by(|a, b| a.device.cmp(&b.device));

    // Keep the agent's per-scan reason (e.g. the bundled smartctl is missing)
    // visible to the page even when the agent itself answered 200.
    if !report.error.is_empty() && !errors.iter().any(|e| e == &report.error) {
        errors.push(report.error.clone());
    }

    json(
        StatusCode::OK,
        serde_json::to_value(DiskHealthResponse {
            smartctl_available: report.smartctl_available,
            error: errors.join("; "),
            temperature_warning_c: threshold_from_env("DISK_HEALTH_TEMPERATURE_C", 55),
            wear_warning_percent: threshold_from_env("DISK_HEALTH_WEAR_PERCENT", 80),
            disks,
        })
        .unwrap_or_else(|_| serde_json::json!({ "smartctlAvailable": false, "error": "serialization failed", "disks": [] })),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::talos::Disk;

    fn disk(name: &str, kind: &str) -> Disk {
        Disk {
            device_name: name.to_string(),
            disk_type: kind.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn zfs_zvols_are_not_physical_disks() {
        assert!(is_virtual_device("/dev/zd0"));
        assert!(is_virtual_device("/dev/zd16"));
        assert!(!is_real_disk(&disk("/dev/zd0", "SSD")));
        assert!(!is_real_disk(&disk("/dev/zd16", "SSD")));
        assert!(!is_virtual_device("/dev/sdc"));
        assert!(is_real_disk(&disk("/dev/sdc", "HDD")));
        assert!(is_real_disk(&disk("/dev/nvme0n1", "NVME")));
    }

    #[tokio::test]
    async fn manual_start_records_the_self_test_log_baseline() {
        use axum::routing::get;
        use axum::{Json, Router};
        let app = Router::new()
            .route(
                "/api/v1/disks/health",
                get(|| async {
                    Json(serde_json::json!({
                        "smartctlAvailable": true,
                        "disks": [{
                            "device": "/dev/sdb",
                            "smart": { "available": true, "powerOnHours": 100 }
                        }]
                    }))
                }),
            )
            .route(
                "/api/v1/disks/selftest",
                get(|| async {
                    Json(serde_json::json!({
                        "available": true,
                        "inProgress": false,
                        "entries": [{
                            "kind": "short",
                            "status": "completed",
                            "passed": true,
                            "hours": 90,
                            "result": "old"
                        }]
                    }))
                })
                .post(|| async { Json(serde_json::json!({ "started": true })) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let mut state = crate::state::AppState::for_test("test-secret");
        state.agent = Some(std::sync::Arc::new(
            crate::agent::Client::new(&format!("http://{addr}"), "token", "").unwrap(),
        ));
        let started =
            start_selftest_now(&state, "/dev/sdb", crate::agent::SelfTestKind::Short, None)
                .await
                .expect("manual self-test start");
        assert!(started.started);
        let entry = state.smart_selftests.get("/dev/sdb").expect("state");
        assert!(entry.pending.is_some());
        let baseline = entry.pending_baseline.expect("baseline recorded");
        assert_eq!(baseline.fingerprints.len(), 1);
        assert!(baseline.fingerprints[0].contains("|completed|"));
    }

    #[tokio::test]
    async fn a_refused_start_records_the_actually_running_kind_with_its_baseline() {
        use axum::routing::get;
        use axum::{Json, Router};
        let app = Router::new()
            .route(
                "/api/v1/disks/health",
                get(|| async {
                    Json(serde_json::json!({
                        "smartctlAvailable": true,
                        "disks": [{
                            "device": "/dev/sdb",
                            "smart": { "available": true, "powerOnHours": 100 }
                        }]
                    }))
                }),
            )
            .route(
                "/api/v1/disks/selftest",
                get(|| async {
                    Json(serde_json::json!({
                        "available": true,
                        "inProgress": true,
                        "entries": [{
                            "kind": "long",
                            "status": "in progress",
                            "passed": false,
                            "hours": 100,
                            "result": "50% remaining"
                        }]
                    }))
                })
                .post(|| async {
                    Json(serde_json::json!({
                        "started": false,
                        "message": "a long self-test is already running"
                    }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let mut state = crate::state::AppState::for_test("test-secret");
        state.agent = Some(std::sync::Arc::new(
            crate::agent::Client::new(&format!("http://{addr}"), "token", "").unwrap(),
        ));
        // A stale pending marker bypasses the earlier "already running" refusal
        // and reaches the refused-start reconciliation branch.
        let stale = chrono::Utc::now() - chrono::Duration::hours(48);
        let _ = state.smart_selftests.update("/dev/sdb", |entry| {
            entry.pending = Some(crate::smart_selftest_schedule::PendingTest {
                kind: "short".to_string(),
                started_at: stale,
                start_hours: Some(1),
            });
        });
        let result =
            start_selftest_now(&state, "/dev/sdb", crate::agent::SelfTestKind::Short, None)
                .await
                .expect("the refused start is acknowledged");
        assert!(!result.started);
        let entry = state.smart_selftests.get("/dev/sdb").expect("state");
        let pending = entry.pending.expect("pending marker kept");
        assert_eq!(pending.kind, "long", "pending must record the running kind");
        let baseline = entry.pending_baseline.expect("baseline recorded");
        assert!(
            baseline.saw_in_progress,
            "attaching to a running test marks it observed"
        );
        assert_eq!(baseline.fingerprints.len(), 1);
        assert!(
            baseline.fingerprints[0].starts_with("long|in progress|"),
            "{:?}",
            baseline.fingerprints
        );
    }

    #[test]
    fn other_virtual_devices_are_excluded() {
        for name in [
            "/dev/loop0",
            "/dev/zram0",
            "/dev/dm-0",
            "/dev/md0",
            "/dev/sr0",
        ] {
            assert!(is_virtual_device(name), "{name}");
        }
    }
}
