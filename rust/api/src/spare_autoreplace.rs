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

/// Separator inside a state key. `\x1f` cannot appear in a ZFS pool name or a
/// device path, so `(pool, vdev)` keys are unambiguous.
const KEY_SEP: char = '\u{1f}';

/// The state key for one `(pool, vdev)` pair. The store is shared by every
/// pool, so the pool is part of the key: a pass that evaluates one pool must
/// never prune another pool's counters (that would defeat the two-pass gate on
/// any host with more than one pool).
pub fn state_key(pool: &str, vdev: &str) -> String {
    format!("{pool}{KEY_SEP}{vdev}")
}

/// Split a state key back into `(pool, vdev)`. Malformed legacy keys (no
/// separator) report an empty pool so they are pruned by a full-pass view.
fn split_key(key: &str) -> (&str, &str) {
    key.split_once(KEY_SEP).unwrap_or(("", key))
}

/// The persisted auto-activation state, keyed by `(pool, vdev)`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoReplaceState {
    /// Consecutive faulted passes already seen, keyed by [`state_key`]. A value
    /// of `FAULT_CONFIRM_PASSES` or more means the vdev is confirmed faulted.
    #[serde(default)]
    pub fault_seen: BTreeMap<String, u32>,
    /// Activation latches (in progress, activated or failed), keyed by
    /// [`state_key`], so a vdev is never acted on twice.
    #[serde(default)]
    pub latches: BTreeMap<String, ActivationLatch>,
}

impl AutoReplaceState {
    /// Every `(pool, vdev)` key currently present, for a full-pass prune.
    pub fn keys(&self) -> impl Iterator<Item = (&str, &str)> {
        self.fault_seen
            .keys()
            .chain(self.latches.keys())
            .map(|key| split_key(key))
    }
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
/// persist. `pool` scopes every key so another pool's counters are untouched;
/// `enabled` is the per-pool opt-in (read from the ZFS property by the caller).
///
/// Rules are applied in order:
/// 1. opt-in off → `Disabled` (only this pool's counters are dropped).
/// 2. a scrub/resilver in progress → `Busy` (counters are preserved but do not
///    advance, so a faulted disk plus a running scrub never auto-activates).
/// 3. every non-latched faulted leaf has its counter advanced this pass, so a
///    second faulted vdev can confirm even while the first is being replaced.
/// 4. the lowest-name leaf that has reached `FAULT_CONFIRM_PASSES` is acted on:
///    - already latched leaves are skipped (never a second activation);
///    - none confirmed yet → `Waiting`;
///    - confirmed and no spare → `NoSpare`;
///    - confirmed and a spare → `Activate` (the caller writes the latch).
pub fn decide(
    pool: &str,
    health: &PoolHealth,
    enabled: bool,
    state: &AutoReplaceState,
) -> (Decision, AutoReplaceState) {
    let mut next = state.clone();
    let leaves = faulted_leaves(health);
    let live: std::collections::BTreeSet<String> = leaves
        .iter()
        .map(|leaf| state_key(pool, &leaf.key()))
        .collect();

    // Drop this pool's counters for vdevs that are no longer faulted (they
    // recovered or were replaced), so a future fault starts over. Other pools
    // are untouched.
    next.fault_seen.retain(|key, _| {
        let (owner, _) = split_key(key);
        owner != pool || live.contains(key)
    });

    if !enabled {
        next.fault_seen.retain(|key, _| split_key(key).0 != pool);
        return (Decision::Disabled, next);
    }

    if leaves.is_empty() {
        return (Decision::NoFault, next);
    }

    if scan_in_progress(&health.scan, health.scan_status.as_ref()) {
        return (Decision::Busy, next);
    }

    // Advance every non-latched leaf one pass. Latched leaves are finished.
    let mut waiting: Option<(FaultedLeaf, u32)> = None;
    let mut confirmed: Vec<FaultedLeaf> = Vec::new();
    for leaf in &leaves {
        let key = state_key(pool, &leaf.key());
        if next.latches.contains_key(&key) {
            continue;
        }
        let passes = next.fault_seen.get(&key).copied().unwrap_or(0) + 1;
        next.fault_seen.insert(key, passes);
        if passes < FAULT_CONFIRM_PASSES {
            if waiting.is_none() {
                waiting = Some((leaf.clone(), passes));
            }
        } else {
            confirmed.push(leaf.clone());
        }
    }

    let Some(vdev) = confirmed.into_iter().next() else {
        // Everything is either latched or still being confirmed. If every
        // faulted leaf is latched, say so; otherwise report the first wait.
        if let Some((vdev, passes)) = waiting {
            return (Decision::Waiting { vdev, passes }, next);
        }
        let first = leaves
            .into_iter()
            .next()
            .expect("leaves is non-empty in this branch");
        return (Decision::AlreadyHandled { vdev: first }, next);
    };

    let spares = available_spares(health);
    let Some(spare) = spares.into_iter().next() else {
        return (Decision::NoSpare { vdev }, next);
    };
    (Decision::Activate { vdev, spare }, next)
}

/// Drop state for pools that no longer exist. Call once per full watcher pass
/// with the live pool names, so a removed pool does not leak counters forever.
pub fn prune_missing_pools(
    state: &AutoReplaceState,
    live_pools: &std::collections::BTreeSet<String>,
) -> AutoReplaceState {
    let mut next = state.clone();
    next.fault_seen
        .retain(|key, _| live_pools.contains(split_key(key).0));
    next.latches
        .retain(|key, _| live_pools.contains(split_key(key).0));
    next
}

/// Write an in-progress latch *before* a replace is dispatched, so a crash
/// during the call cannot re-activate the same vdev on restart.
pub fn record_attempting(
    state: &AutoReplaceState,
    pool: &str,
    vdev: &FaultedLeaf,
    spare: &str,
) -> AutoReplaceState {
    let mut next = state.clone();
    let key = state_key(pool, &vdev.key());
    next.fault_seen.remove(&key);
    next.latches.insert(
        key,
        ActivationLatch {
            outcome: "attempting".to_string(),
            spare: spare.to_string(),
            detail: String::new(),
        },
    );
    next
}

/// Record a completed activation attempt in the state and persist it. The
/// fault counter for the vdev is cleared: the latch alone now governs it.
pub fn record_attempt(
    state: &AutoReplaceState,
    pool: &str,
    vdev: &FaultedLeaf,
    spare: &str,
    ok: bool,
    detail: &str,
) -> AutoReplaceState {
    let mut next = state.clone();
    let key = state_key(pool, &vdev.key());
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
    /// The on-disk schema is newer than this build understands. While set the
    /// store never writes (a rewrite would discard latches the newer build
    /// owns) and [`Store::poisoned`] lets the watcher refuse to activate.
    poisoned: std::sync::atomic::AtomicBool,
}

impl Store {
    /// `path` may be empty for an in-memory store (tests / no state volume).
    pub fn new(path: &str) -> Self {
        let mut store = Self {
            path: path.to_string(),
            doc: Mutex::new(Document::default()),
            poisoned: std::sync::atomic::AtomicBool::new(false),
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
            Ok(doc) => {
                if doc.version > SCHEMA_VERSION {
                    tracing::warn!(
                        "spare auto-replace state {} has schema version {}; newer than supported {} — refusing writes and auto-activation",
                        self.path,
                        doc.version,
                        SCHEMA_VERSION
                    );
                    // Fail closed: leave the file untouched, expose no state and
                    // poison the store so no pass rewrites it at v1.
                    self.poisoned
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    return;
                }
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

    /// Whether the on-disk file was written by a newer schema. A poisoned
    /// store exposes no state and refuses every write, so the watcher must not
    /// activate anything.
    pub fn poisoned(&self) -> bool {
        self.poisoned.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn state(&self) -> AutoReplaceState {
        self.doc.lock().unwrap().state.clone()
    }

    /// Replace the persisted state. Persist-then-swap: memory never gets ahead
    /// of disk. A poisoned store refuses to write, so a newer schema is never
    /// downgraded and its latches are never lost.
    pub fn set_state(&self, state: AutoReplaceState) -> Result<(), String> {
        if self.poisoned() {
            return Err(format!(
                "spare auto-replace state {} was written by a newer schema; refusing to overwrite it",
                self.path
            ));
        }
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
        let (decision, _) = decide("tank", &h, true, &AutoReplaceState::default());
        assert_eq!(decision, Decision::NoFault);
    }

    #[test]
    fn first_pass_waits_for_confirmation() {
        let h = one_faulted();
        let (decision, next) = decide("tank", &h, true, &AutoReplaceState::default());
        match decision {
            Decision::Waiting { vdev, passes } => {
                assert_eq!(vdev.name, "/dev/sdc");
                assert_eq!(passes, 1);
            }
            other => panic!("expected Waiting, got {other:?}"),
        }
        assert_eq!(
            next.fault_seen.get(&state_key("tank", "/dev/sdc")),
            Some(&1)
        );
    }

    #[test]
    fn second_pass_activates() {
        let h = one_faulted();
        let (_, once) = decide("tank", &h, true, &AutoReplaceState::default());
        let (decision, _) = decide("tank", &h, true, &once);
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
        seed.fault_seen.insert(state_key("tank", "/dev/sdc"), 5);
        let (decision, next) = decide("tank", &h, true, &seed);
        assert_eq!(decision, Decision::Busy);
        assert_eq!(
            next.fault_seen.get(&state_key("tank", "/dev/sdc")),
            Some(&5)
        );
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
        let (decision, _) = decide("tank", &h, true, &AutoReplaceState::default());
        assert_eq!(decision, Decision::Busy);
    }

    #[test]
    fn disabled_pool_does_nothing() {
        let h = one_faulted();
        let (decision, next) = decide("tank", &h, false, &AutoReplaceState::default());
        assert_eq!(decision, Decision::Disabled);
        assert!(next.fault_seen.is_empty());
    }

    #[test]
    fn already_latched_vdev_never_activates_again() {
        let h = one_faulted();
        let mut seed = AutoReplaceState::default();
        seed.latches.insert(
            state_key("tank", "/dev/sdc"),
            ActivationLatch {
                outcome: "activated".to_string(),
                spare: "/dev/sdd".to_string(),
                detail: String::new(),
            },
        );
        let (decision, _) = decide("tank", &h, true, &seed);
        assert!(matches!(decision, Decision::AlreadyHandled { .. }));
    }

    #[test]
    fn failed_latch_stops_retry() {
        let h = one_faulted();
        let state = record_attempt(
            &AutoReplaceState::default(),
            "tank",
            &FaultedLeaf {
                name: "/dev/sdc".to_string(),
                vdev: "mirror-0".to_string(),
            },
            "/dev/sdd",
            false,
            "zpool replace failed",
        );
        let (decision, _) = decide("tank", &h, true, &state);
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
        seed.fault_seen.insert(state_key("tank", "/dev/sdc"), 1);
        let (decision, _) = decide("tank", &h, true, &seed);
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
        seed.fault_seen.insert(state_key("tank", "/dev/sdc"), 1);
        let (decision, _) = decide("tank", &h, true, &seed);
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
        let (_, once) = decide("tank", &h, true, &AutoReplaceState::default());
        assert_eq!(
            once.fault_seen.get(&state_key("tank", "/dev/sdc")),
            Some(&1)
        );
        // The disk comes back: no faulted leaves, so the counter is dropped.
        h.config[0].devices = vec![mirror(vec![
            leaf("/dev/sdb", "ONLINE"),
            leaf("/dev/sdc", "ONLINE"),
        ])];
        let (_, next) = decide("tank", &h, true, &once);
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
            state_key("tank", "/dev/sdc"),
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
    fn a_second_pool_does_not_reset_the_first_pools_counter() {
        // CRITICAL regression: with one shared store, evaluating pool B must
        // not prune pool A's counter. Interleave the two pools and confirm.
        let a = one_faulted(); // named "tank"
        let b = {
            let mut h = one_faulted();
            h.name = "other".to_string();
            h.config[0].name = "other".to_string();
            h
        };

        // Pass 1: A sees the fault, B is healthy/enabled.
        let (d_a, state) = decide("tank", &a, true, &AutoReplaceState::default());
        assert!(matches!(d_a, Decision::Waiting { passes: 1, .. }));
        let (_d_b, state) = decide("other", &b, true, &state);
        assert_eq!(
            state.fault_seen.get(&state_key("tank", "/dev/sdc")),
            Some(&1),
            "pool B must not wipe pool A's counter"
        );

        // Pass 2 for A: it must now activate even though B was evaluated.
        let (d_a2, _state) = decide("tank", &a, true, &state);
        assert!(
            matches!(d_a2, Decision::Activate { .. }),
            "pool A must confirm on its own second pass, got {d_a2:?}"
        );
    }

    #[test]
    fn a_latched_leaf_does_not_block_a_second_faulted_vdev() {
        // WARNING regression: the first (lowest) leaf is latched, so a second
        // faulted disk in the same pool must still be considered.
        let h = health(
            vec![
                leaf("/dev/sdb", "FAULTED"),
                leaf("/dev/sdc", "FAULTED"),
                leaf("/dev/sdd", "ONLINE"),
            ],
            vec![device("/dev/sde", "AVAIL")],
            "none requested",
        );
        let mut state = AutoReplaceState::default();
        state.latches.insert(
            state_key("tank", "/dev/sdb"),
            ActivationLatch {
                outcome: "activated".to_string(),
                spare: "/dev/sde".to_string(),
                detail: String::new(),
            },
        );
        state.fault_seen.insert(state_key("tank", "/dev/sdc"), 1);
        let (decision, _) = decide("tank", &h, true, &state);
        match decision {
            Decision::Activate { vdev, spare } => {
                assert_eq!(vdev.name, "/dev/sdc");
                assert_eq!(spare.name, "/dev/sde");
            }
            other => panic!("the second faulted vdev must activate, got {other:?}"),
        }
    }

    #[test]
    fn attempting_latch_survives_a_crash_before_the_result() {
        // WARNING regression: the in-progress latch is written before the
        // replace, so a crash cannot re-activate the vdev on restart.
        let h = one_faulted();
        let mut confirmed = AutoReplaceState::default();
        confirmed
            .fault_seen
            .insert(state_key("tank", "/dev/sdc"), 2);
        let vdev = FaultedLeaf {
            name: "/dev/sdc".to_string(),
            vdev: "mirror-0".to_string(),
        };
        let attempting = record_attempting(&confirmed, "tank", &vdev, "/dev/sdd");
        // Restart: load the persisted state and decide again.
        let (decision, _) = decide("tank", &h, true, &attempting);
        assert!(
            matches!(decision, Decision::AlreadyHandled { .. }),
            "an `attempting` latch must prevent a re-activation after a crash"
        );
    }

    #[test]
    fn prune_missing_pools_drops_only_absent_pools() {
        let mut state = AutoReplaceState::default();
        state.fault_seen.insert(state_key("tank", "/dev/sdc"), 1);
        state.fault_seen.insert(state_key("gone", "/dev/sdc"), 1);
        let mut live = std::collections::BTreeSet::new();
        live.insert("tank".to_string());
        let pruned = prune_missing_pools(&state, &live);
        assert!(pruned
            .fault_seen
            .contains_key(&state_key("tank", "/dev/sdc")));
        assert!(!pruned
            .fault_seen
            .contains_key(&state_key("gone", "/dev/sdc")));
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
        assert!(store.poisoned(), "a newer schema must poison the store");
        // A write must be refused and the newer file left byte-identical.
        let before = std::fs::read_to_string(&path).unwrap();
        let err = store
            .set_state(AutoReplaceState::default())
            .expect_err("a poisoned store must refuse writes");
        assert!(err.contains("newer schema"), "{err}");
        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(before, after, "the newer file must not be rewritten");
        std::fs::remove_dir_all(&dir).ok();
    }
}
