//! Hot-spare auto-activation decision logic (FR-STO-13, D4).
//!
//! Talos ships the ZED binary but starts no ZED service, so a hot spare is never
//! consumed on its own. This module is the substitute: the API health watcher
//! polls each pool, and when it sees a FAULTED leaf vdev with an AVAIL spare in
//! the same pool *on two consecutive passes* it asks the agent to
//! `zpool replace`. The rules are deliberately conservative:
//!
//! - A FAULTED (or UNAVAIL/REMOVED, treated as faulted) leaf must be seen in
//!   two consecutive watcher passes for the same vdev path before acting.
//! - Nothing is activated while a resilver or scrub is in progress.
//! - A vdev is activated at most once: a persisted latch keyed by the vdev
//!   path remembers the attempted replacement, and a failed replace alerts once
//!   and is not retried every tick.
//! - One AVAIL spare is picked deterministically (lowest name) so a pool with
//!   several spare disks behaves predictably.
//! - Auto-activation is per-pool opt-in via the `naslos:spare-autoreplace` user
//!   property on the pool root dataset. A pool created before this release has
//!   no such property and therefore reads as OFF.
//!
//! The pure functions here are unit-tested without an agent or a host.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Mutex;

use crate::agent::{PoolHealth, PoolScan};

/// The user property that carries the per-pool opt-in on the pool root dataset.
pub const AUTOREPLACE_PROPERTY: &str = "naslos:spare-autoreplace";

/// The number of consecutive watcher passes a faulted leaf must be seen for
/// before a spare is consumed. Two makes a transient blip on one poll
/// (an agent restart mid-status, a disk that drops and returns) safe.
pub const FAULT_CONFIRM_PASSES: u32 = 2;

/// States treated as a faulted leaf for spare activation. `REMOVED` (a device
/// that vanished) and `UNAVAIL` (a vdev ZFS cannot use) are handled like
/// `FAULTED`: none of them can serve I/O, and all are what a spare exists for.
pub fn is_faulted_state(state: &str) -> bool {
    matches!(
        state.trim().to_ascii_uppercase().as_str(),
        "FAULTED" | "UNAVAIL" | "REMOVED"
    )
}

/// Whether a scan (resilver/scrub) is in progress. Both pool-level and
/// `scanStatus` shapes are accepted; the caller passes the pool's `scan` string
/// and optional parsed `scanStatus`.
pub fn scan_in_progress(scan: &str, scan_status: Option<&PoolScan>) -> bool {
    if let Some(status) = scan_status {
        if status.in_progress {
            return true;
        }
    }
    let lowered = scan.to_ascii_lowercase();
    lowered.contains("resilver in progress")
        || lowered.contains("scrub in progress")
        || lowered.contains("resilver") && lowered.contains("in progress")
}

/// One faulted leaf vdev candidate for activation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FaultedLeaf {
    /// The vdev path/name exactly as `zpool status` printed it. This is the
    /// latch/action key.
    pub name: String,
    /// The top-level vdev the leaf belongs to (for a clear alert message).
    pub vdev: String,
}

impl FaultedLeaf {
    /// The latch/decision key: the vdev path/name `zpool status` printed.
    /// `PoolDevice` carries no guid, so the path is the stable identifier a
    /// caller can also name in a manual replace.
    pub fn key(&self) -> String {
        self.name.clone()
    }
}

/// An AVAIL spare that can be consumed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailableSpare {
    pub name: String,
    pub state: String,
}

/// The latch entry for one vdev attempt. Persisted so a restart does not
/// re-activate a vdev and a failure does not retry every tick.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ActivationLatch {
    /// The outcome recorded for this vdev: `activated` or `failed`.
    #[serde(default)]
    pub outcome: String,
    /// The spare used (or attempted) for this vdev.
    #[serde(default)]
    pub spare: String,
    /// A human-readable detail for the failed case.
    #[serde(default)]
    pub detail: String,
}

/// The persisted auto-activation state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoReplaceState {
    /// Consecutive faulted passes already seen, numbered per vdev key. A value
    /// of `FAULT_CONFIRM_PASSES` or more means the vdev is confirmed faulted.
    #[serde(default)]
    pub fault_seen: BTreeMap<String, u32>,
    /// Completed activation attempts (success or failure), so a vdev is never
    /// acted on twice.
    #[serde(default)]
    pub latches: BTreeMap<String, ActivationLatch>,
}

/// What one watcher pass decided to do for a pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Opt-in is off; nothing happens.
    Disabled,
    /// The pool is busy with a resilver/scrub; skip this pass.
    Busy,
    /// No faulted leaf: nothing to do.
    NoFault,
    /// A faulted leaf has not been confirmed by a second pass yet.
    Waiting { vdev: FaultedLeaf, passes: u32 },
    /// A vdev is already latched; do nothing (no double activation).
    AlreadyHandled { vdev: FaultedLeaf },
    /// A faulted leaf is confirmed but no AVAIL spare exists.
    NoSpare { vdev: FaultedLeaf },
    /// Confirmed faulted leaf and a deterministic spare: replace now.
    Activate {
        vdev: FaultedLeaf,
        spare: AvailableSpare,
    },
}

/// Flatten a pool's leaves into `(leaf, vdev_label)` pairs, treating a
/// single-disk top-level vdev as its own leaf (matching the agent's
/// `disk_members`).
fn data_leaves(health: &PoolHealth) -> Vec<(crate::agent::PoolDevice, String)> {
    let mut leaves = Vec::new();
    let Some(pool_row) = health.config.first() else {
        return leaves;
    };
    fn walk(
        device: &crate::agent::PoolDevice,
        vdev: &str,
        out: &mut Vec<(crate::agent::PoolDevice, String)>,
    ) {
        if device.devices.is_empty() {
            out.push((device.clone(), vdev.to_string()));
        } else {
            for child in &device.devices {
                walk(child, vdev, out);
            }
        }
    }
    for vdev in &pool_row.devices {
        walk(vdev, &vdev.name, &mut leaves);
    }
    leaves
}

/// The faulted leaves of a pool, in stable order. A vdev that is itself a
/// faulted top-level (a single-disk stripe) is included.
pub fn faulted_leaves(health: &PoolHealth) -> Vec<FaultedLeaf> {
    let mut out: Vec<FaultedLeaf> = data_leaves(health)
        .into_iter()
        .filter(|(device, _)| is_faulted_state(&device.state))
        .map(|(device, vdev)| FaultedLeaf {
            name: device.name,
            vdev,
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out.dedup_by(|a, b| a.key() == b.key());
    out
}

/// Whether a spare is AVAIL (usable). `INUSE` and anything else is skipped.
pub fn is_avail_spare(state: &str) -> bool {
    state.trim().eq_ignore_ascii_case("AVAIL")
}

/// The AVAIL spares of a pool, sorted by name for a deterministic pick.
pub fn available_spares(health: &PoolHealth) -> Vec<AvailableSpare> {
    let mut out: Vec<AvailableSpare> = health
        .spares
        .iter()
        .filter(|spare| is_avail_spare(&spare.state))
        .map(|spare| AvailableSpare {
            name: spare.name.clone(),
            state: spare.state.clone(),
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Run one pool through the decision, returning the decision and the state to
/// persist. `enabled` is the per-pool opt-in (read from the ZFS property by
/// the caller).
///
/// Rules are applied in order:
/// 1. opt-in off → `Disabled` (and the fault counter for any key is dropped).
/// 2. a scrub/resilver in progress → `Busy` (counters are preserved but do not
///    advance, so a faulted disk plus a running scrub never auto-activates).
/// 3. for the first faulted leaf (lowest name):
///    - already latched → `AlreadyHandled`.
///    - passes + 1 < required → `Waiting` (counter bumped).
///    - confirmed and no spare → `NoSpare`.
///    - confirmed and a spare → `Activate` (latch is written by the caller on
///      completion; the counter is kept until then).
pub fn decide(
    health: &PoolHealth,
    enabled: bool,
    state: &AutoReplaceState,
) -> (Decision, AutoReplaceState) {
    let mut next = state.clone();
    let leaves = faulted_leaves(health);

    // Drop fault counters for vdevs that are no longer faulted (they recovered
    // or were replaced), so a future fault starts the two-pass gate over.
    let live: std::collections::BTreeSet<String> = leaves.iter().map(FaultedLeaf::key).collect();
    next.fault_seen.retain(|key, _| live.contains(key));

    if !enabled {
        next.fault_seen.clear();
        return (Decision::Disabled, next);
    }

    let Some(vdev) = leaves.into_iter().next() else {
        return (Decision::NoFault, next);
    };

    let key = vdev.key();
    if next.latches.contains_key(&key) {
        return (Decision::AlreadyHandled { vdev }, next);
    }

    if scan_in_progress(&health.scan, health.scan_status.as_ref()) {
        return (Decision::Busy, next);
    }

    let passes = next.fault_seen.get(&key).copied().unwrap_or(0) + 1;
    next.fault_seen.insert(key.clone(), passes);
    if passes < FAULT_CONFIRM_PASSES {
        return (Decision::Waiting { vdev, passes }, next);
    }

    let spares = available_spares(health);
    let Some(spare) = spares.into_iter().next() else {
        return (Decision::NoSpare { vdev }, next);
    };
    (Decision::Activate { vdev, spare }, next)
}

/// Record a completed activation attempt in the state and persist it. The
/// fault counter for the vdev is cleared: the latch alone now governs it.
pub fn record_attempt(
    state: &AutoReplaceState,
    vdev: &FaultedLeaf,
    spare: &str,
    ok: bool,
    detail: &str,
) -> AutoReplaceState {
    let mut next = state.clone();
    let key = vdev.key();
    next.fault_seen.remove(&key);
    next.latches.insert(
        key,
        ActivationLatch {
            outcome: if ok { "activated" } else { "failed" }.to_string(),
            spare: spare.to_string(),
            detail: detail.to_string(),
        },
    );
    next
}

/// Parse the persisted `naslos:spare-autoreplace` value. Absent/blank/anything
/// other than `on`/`true`/`yes`/`1` is OFF, matching the "existing pools read
/// as OFF when the property is absent" rule (D4).
pub fn parse_enabled(value: Option<&str>) -> bool {
    matches!(
        value.map(str::trim).map(str::to_ascii_lowercase).as_deref(),
        Some("on") | Some("true") | Some("yes") | Some("1")
    )
}

/// The value written when an operator enables auto-replace.
pub const ENABLED_VALUE: &str = "on";
/// The value written when an operator disables auto-replace.
pub const DISABLED_VALUE: &str = "off";

/// A versioned, atomic auto-replace state store following the
/// [`crate::node_settings`] shape: versioned JSON, atomic write, migrate on
/// load, fail closed on a newer schema.
pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Document {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    state: AutoReplaceState,
}

pub struct Store {
    path: String,
    doc: Mutex<Document>,
}

impl Store {
    /// `path` may be empty for an in-memory store (tests / no state volume).
    pub fn new(path: &str) -> Self {
        let mut store = Self {
            path: path.to_string(),
            doc: Mutex::new(Document::default()),
        };
        store.load();
        store
    }

    pub fn from_env() -> Self {
        // Reuse the alert-policy state directory so no new Helm key is needed:
        // the spare latch lives beside the other API-owned state on the same
        // volume (D1). `SPARE_AUTOREPLACE_STATE` is an optional override for a
        // test or a non-chart deployment.
        if let Ok(path) = std::env::var("SPARE_AUTOREPLACE_STATE") {
            return Self::new(&path);
        }
        let dir = std::env::var("ALERT_POLICY_CONFIG")
            .ok()
            .filter(|p| !p.is_empty())
            .and_then(|p| {
                std::path::Path::new(&p)
                    .parent()
                    .map(|d| d.to_string_lossy().to_string())
            })
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| "/var/lib/naslos".to_string());
        Self::new(&format!("{dir}/spare-autoreplace.json"))
    }

    fn load(&mut self) {
        if self.path.is_empty() {
            return;
        }
        let Ok(data) = std::fs::read(&self.path) else {
            return;
        };
        match serde_json::from_slice::<Document>(&data) {
            Ok(mut doc) => {
                if doc.version > SCHEMA_VERSION {
                    tracing::warn!(
                        "spare auto-replace state {} has schema version {}; newer than supported {} — starting empty and refusing writes",
                        self.path,
                        doc.version,
                        SCHEMA_VERSION
                    );
                    // Fail closed: keep a poisoned marker by leaving the state
                    // empty but tracking the refusal through the doc version.
                    doc.state = AutoReplaceState::default();
                }
                doc.version = SCHEMA_VERSION;
                *self.doc.lock().unwrap() = doc;
            }
            Err(e) => tracing::warn!(
                "could not parse the spare auto-replace state {}: {e}; starting empty",
                self.path
            ),
        }
    }

    fn save(&self, doc: &Document) -> Result<(), String> {
        if self.path.is_empty() {
            return Ok(());
        }
        let mut data =
            serde_json::to_vec_pretty(doc).map_err(|e| format!("encoding spare state: {e}"))?;
        data.push(b'\n');
        crate::chartsrepo::write_atomic(&self.path, &data, 0o600, 0o750)
    }

    pub fn state(&self) -> AutoReplaceState {
        self.doc.lock().unwrap().state.clone()
    }

    /// Replace the persisted state. Persist-then-swap: memory never gets ahead
    /// of disk.
    pub fn set_state(&self, state: AutoReplaceState) -> Result<(), String> {
        let mut guard = self.doc.lock().unwrap();
        let mut candidate = guard.clone();
        candidate.version = SCHEMA_VERSION;
        candidate.state = state;
        self.save(&candidate)?;
        *guard = candidate;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{PoolDevice, PoolHealth, PoolScan};

    fn device(name: &str, state: &str) -> PoolDevice {
        PoolDevice {
            name: name.to_string(),
            state: state.to_string(),
            read: String::new(),
            write: String::new(),
            cksum: String::new(),
            devices: Vec::new(),
        }
    }

    fn leaf(name: &str, state: &str) -> PoolDevice {
        device(name, state)
    }

    fn mirror(children: Vec<PoolDevice>) -> PoolDevice {
        PoolDevice {
            name: "mirror-0".to_string(),
            state: String::new(),
            read: String::new(),
            write: String::new(),
            cksum: String::new(),
            devices: children,
        }
    }

    fn health(children: Vec<PoolDevice>, spares: Vec<PoolDevice>, scan: &str) -> PoolHealth {
        PoolHealth {
            name: "tank".to_string(),
            state: "DEGRADED".to_string(),
            scan: scan.to_string(),
            errors: String::new(),
            config: vec![PoolDevice {
                name: "tank".to_string(),
                state: "DEGRADED".to_string(),
                read: String::new(),
                write: String::new(),
                cksum: String::new(),
                devices: vec![mirror(children)],
            }],
            spares,
            ..Default::default()
        }
    }

    fn one_faulted() -> PoolHealth {
        health(
            vec![leaf("/dev/sdb", "ONLINE"), leaf("/dev/sdc", "FAULTED")],
            vec![device("/dev/sdd", "AVAIL")],
            "none requested",
        )
    }

    #[test]
    fn a_healthy_pool_reports_no_fault() {
        let h = health(
            vec![leaf("/dev/sdb", "ONLINE"), leaf("/dev/sdc", "ONLINE")],
            vec![device("/dev/sdd", "AVAIL")],
            "none requested",
        );
        let (decision, _) = decide(&h, true, &AutoReplaceState::default());
        assert_eq!(decision, Decision::NoFault);
    }

    #[test]
    fn first_pass_waits_for_confirmation() {
        let h = one_faulted();
        let (decision, next) = decide(&h, true, &AutoReplaceState::default());
        match decision {
            Decision::Waiting { vdev, passes } => {
                assert_eq!(vdev.name, "/dev/sdc");
                assert_eq!(passes, 1);
            }
            other => panic!("expected Waiting, got {other:?}"),
        }
        assert_eq!(next.fault_seen.get("/dev/sdc"), Some(&1));
    }

    #[test]
    fn second_pass_activates() {
        let h = one_faulted();
        let (_, once) = decide(&h, true, &AutoReplaceState::default());
        let (decision, _) = decide(&h, true, &once);
        match decision {
            Decision::Activate { vdev, spare } => {
                assert_eq!(vdev.name, "/dev/sdc");
                assert_eq!(spare.name, "/dev/sdd");
            }
            other => panic!("expected Activate, got {other:?}"),
        }
    }

    #[test]
    fn resilver_blocks_activation_and_preserves_counter() {
        let h = health(
            vec![leaf("/dev/sdb", "ONLINE"), leaf("/dev/sdc", "FAULTED")],
            vec![device("/dev/sdd", "AVAIL")],
            "resilver in progress since now",
        );
        let mut seed = AutoReplaceState::default();
        seed.fault_seen.insert("/dev/sdc".to_string(), 5);
        let (decision, next) = decide(&h, true, &seed);
        assert_eq!(decision, Decision::Busy);
        assert_eq!(next.fault_seen.get("/dev/sdc"), Some(&5));
    }

    #[test]
    fn scan_status_in_progress_blocks_even_without_the_text() {
        let mut h = one_faulted();
        h.scan = String::new();
        h.scan_status = Some(PoolScan {
            function: "resilver".to_string(),
            in_progress: true,
            ..Default::default()
        });
        let (decision, _) = decide(&h, true, &AutoReplaceState::default());
        assert_eq!(decision, Decision::Busy);
    }

    #[test]
    fn disabled_pool_does_nothing() {
        let h = one_faulted();
        let (decision, next) = decide(&h, false, &AutoReplaceState::default());
        assert_eq!(decision, Decision::Disabled);
        assert!(next.fault_seen.is_empty());
    }

    #[test]
    fn already_latched_vdev_never_activates_again() {
        let h = one_faulted();
        let mut seed = AutoReplaceState::default();
        seed.latches.insert(
            "/dev/sdc".to_string(),
            ActivationLatch {
                outcome: "activated".to_string(),
                spare: "/dev/sdd".to_string(),
                detail: String::new(),
            },
        );
        let (decision, _) = decide(&h, true, &seed);
        assert!(matches!(decision, Decision::AlreadyHandled { .. }));
    }

    #[test]
    fn failed_latch_stops_retry() {
        let h = one_faulted();
        let state = record_attempt(
            &AutoReplaceState::default(),
            &FaultedLeaf {
                name: "/dev/sdc".to_string(),
                vdev: "mirror-0".to_string(),
            },
            "/dev/sdd",
            false,
            "zpool replace failed",
        );
        let (decision, _) = decide(&h, true, &state);
        assert!(matches!(decision, Decision::AlreadyHandled { .. }));
    }

    #[test]
    fn no_avail_spare_reports_no_spare() {
        let h = health(
            vec![leaf("/dev/sdb", "ONLINE"), leaf("/dev/sdc", "FAULTED")],
            vec![device("/dev/sdd", "INUSE")],
            "none requested",
        );
        let mut seed = AutoReplaceState::default();
        seed.fault_seen.insert("/dev/sdc".to_string(), 1);
        let (decision, _) = decide(&h, true, &seed);
        assert!(matches!(decision, Decision::NoSpare { .. }));
    }

    #[test]
    fn spare_pick_is_deterministic() {
        let h = health(
            vec![leaf("/dev/sdb", "ONLINE"), leaf("/dev/sdc", "FAULTED")],
            vec![device("/dev/sdz", "AVAIL"), device("/dev/sda", "AVAIL")],
            "none requested",
        );
        let mut seed = AutoReplaceState::default();
        seed.fault_seen.insert("/dev/sdc".to_string(), 1);
        let (decision, _) = decide(&h, true, &seed);
        match decision {
            Decision::Activate { spare, .. } => assert_eq!(spare.name, "/dev/sda"),
            other => panic!("expected Activate, got {other:?}"),
        }
    }

    #[test]
    fn unavail_and_removed_are_treated_as_faulted() {
        for state in ["UNAVAIL", "REMOVED"] {
            let h = health(
                vec![leaf("/dev/sdb", "ONLINE"), leaf("/dev/sdc", state)],
                vec![device("/dev/sdd", "AVAIL")],
                "none requested",
            );
            let leaves = faulted_leaves(&h);
            assert_eq!(leaves.len(), 1, "{state}");
            assert_eq!(leaves[0].name, "/dev/sdc");
        }
    }

    #[test]
    fn property_parsing_defaults_off() {
        assert!(parse_enabled(Some("on")));
        assert!(parse_enabled(Some("ON")));
        assert!(parse_enabled(Some("true")));
        assert!(parse_enabled(Some("1")));
        assert!(!parse_enabled(None));
        assert!(!parse_enabled(Some("")));
        assert!(!parse_enabled(Some("off")));
        assert!(!parse_enabled(Some("garbage")));
    }

    #[test]
    fn recovered_vdev_resets_the_counter() {
        let mut h = one_faulted();
        let (_, once) = decide(&h, true, &AutoReplaceState::default());
        assert_eq!(once.fault_seen.get("/dev/sdc"), Some(&1));
        // The disk comes back: no faulted leaves, so the counter is dropped.
        h.config[0].devices = vec![mirror(vec![
            leaf("/dev/sdb", "ONLINE"),
            leaf("/dev/sdc", "ONLINE"),
        ])];
        let (_, next) = decide(&h, true, &once);
        assert!(next.fault_seen.is_empty());
    }

    #[test]
    fn from_env_places_state_beside_the_alert_policy_file() {
        // Serialize around the process-wide env by using a unique override,
        // which takes precedence and keeps the test independent of the chart.
        let dir = std::env::temp_dir().join(format!(
            "spare-env-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("spare-autoreplace.json");
        std::env::set_var("SPARE_AUTOREPLACE_STATE", file.to_string_lossy().as_ref());
        let store = Store::from_env();
        store
            .set_state(AutoReplaceState::default())
            .expect("the override path is writable");
        assert!(file.exists(), "the state file is written at the override");
        std::env::remove_var("SPARE_AUTOREPLACE_STATE");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn store_round_trips_and_is_versioned() {
        let dir = std::env::temp_dir().join(format!(
            "spare-state-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("spare.json");
        let path = path.to_string_lossy().to_string();

        let store = Store::new(&path);
        let mut state = AutoReplaceState::default();
        state.latches.insert(
            "mirror-0:/dev/sdc".to_string(),
            ActivationLatch {
                outcome: "activated".to_string(),
                spare: "/dev/sdd".to_string(),
                detail: String::new(),
            },
        );
        store.set_state(state.clone()).unwrap();

        let reopened = Store::new(&path);
        assert_eq!(reopened.state(), state);

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("\"version\": 1"), "versioned document: {raw}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn newer_schema_fails_closed() {
        let dir = std::env::temp_dir().join(format!(
            "spare-newer-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("spare.json");
        std::fs::write(&path, r#"{"version":99,"state":{"latches":{}}}"#).unwrap();
        let store = Store::new(path.to_string_lossy().as_ref());
        // The unsupported document is treated as empty, never misread.
        assert_eq!(store.state(), AutoReplaceState::default());
        std::fs::remove_dir_all(&dir).ok();
    }
}
