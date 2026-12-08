//! Capacity alert policy and its persisted fired state (FR-ALT-10/11/12).
//!
//! Thresholds are operator-editable from the Notifications page and apply to
//! every alert channel (they are policy, not a per-channel setting). The fired
//! state lives next to the thresholds so a restart does not re-alert a pool
//! that is still above a threshold.
//!
//! This is deliberately a small, alert-owned store — not a general node-settings
//! store (another package owns that). When that store lands, these fields can
//! move into it behind the same `Store` API.
//!
//! Hysteresis: a pool alerts once when usage reaches a threshold and re-arms
//! only after usage drops below that threshold minus `rearmMarginPercent`. A
//! jump across several thresholds alerts once at the highest level reached;
//! lower levels are latched so they do not fire on the way back down.

use std::collections::BTreeMap;
use std::sync::Mutex;

/// The capacity level a pool has reached, ordered by severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum CapacityLevel {
    #[default]
    None,
    Warning,
    Critical,
    Emergency,
}

impl CapacityLevel {
    /// The persisted integer form (0..=3).
    pub fn as_u8(self) -> u8 {
        match self {
            CapacityLevel::None => 0,
            CapacityLevel::Warning => 1,
            CapacityLevel::Critical => 2,
            CapacityLevel::Emergency => 3,
        }
    }

    /// Parse a persisted level; an unknown value is treated as "none".
    pub fn from_u8(value: u8) -> Self {
        match value {
            1 => CapacityLevel::Warning,
            2 => CapacityLevel::Critical,
            3 => CapacityLevel::Emergency,
            _ => CapacityLevel::None,
        }
    }

    /// The alert severity for this level.
    pub fn severity(self) -> &'static str {
        match self {
            CapacityLevel::None => crate::notifications::SEVERITY_WARNING,
            CapacityLevel::Warning => crate::notifications::SEVERITY_WARNING,
            CapacityLevel::Critical => crate::notifications::SEVERITY_ERROR,
            CapacityLevel::Emergency => crate::notifications::SEVERITY_CRITICAL,
        }
    }
}

/// The operator-editable policy. Percentages are whole numbers; the defaults
/// match the documented 80 / 90 / 95 % ladder.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Policy {
    /// Master switch for capacity, quota and scrub-error alerts.
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(rename = "poolWarningPercent", default = "default_warning")]
    pub pool_warning_percent: u8,
    #[serde(rename = "poolCriticalPercent", default = "default_critical")]
    pub pool_critical_percent: u8,
    #[serde(rename = "poolEmergencyPercent", default = "default_emergency")]
    pub pool_emergency_percent: u8,
    /// A dataset (or user/group) quota that is this full raises a near-full
    /// alert (FR-ALT-11).
    #[serde(rename = "quotaPercent", default = "default_quota")]
    pub quota_percent: u8,
    /// How far usage must fall below a threshold before it re-arms.
    #[serde(rename = "rearmMarginPercent", default = "default_margin")]
    pub rearm_margin_percent: u8,
}

fn default_true() -> bool {
    true
}
fn default_warning() -> u8 {
    80
}
fn default_critical() -> u8 {
    90
}
fn default_emergency() -> u8 {
    95
}
fn default_quota() -> u8 {
    90
}
fn default_margin() -> u8 {
    5
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            enabled: true,
            pool_warning_percent: default_warning(),
            pool_critical_percent: default_critical(),
            pool_emergency_percent: default_emergency(),
            quota_percent: default_quota(),
            rearm_margin_percent: default_margin(),
        }
    }
}

impl Policy {
    /// The ascending pool thresholds.
    pub fn pool_thresholds(&self) -> [u8; 3] {
        [
            self.pool_warning_percent,
            self.pool_critical_percent,
            self.pool_emergency_percent,
        ]
    }

    /// Validate a save. Thresholds must be strictly ascending and each within
    /// 1..=100, and the margin MUST be below both the lowest pool threshold and
    /// `quotaPercent`, so a latched alert can always re-arm at 0 %.
    pub fn validate(&self) -> Result<(), String> {
        let [warning, critical, emergency] = self.pool_thresholds();
        for (name, value) in [
            ("poolWarningPercent", warning),
            ("poolCriticalPercent", critical),
            ("poolEmergencyPercent", emergency),
            ("quotaPercent", self.quota_percent),
        ] {
            if value == 0 || value > 100 {
                return Err(format!("{name} must be between 1 and 100"));
            }
        }
        if !(warning < critical && critical < emergency) {
            return Err(
                "pool thresholds must be strictly ascending (warning < critical < emergency)"
                    .to_string(),
            );
        }
        if self.rearm_margin_percent >= 100 {
            return Err("rearmMarginPercent must be below 100".to_string());
        }
        // A margin at or above the lowest threshold/quota makes the re-arm floor
        // zero or negative, so a latched alert could never fall below it and
        // would never re-fire. Require room below both.
        if self.rearm_margin_percent >= warning {
            return Err(format!(
                "rearmMarginPercent must be below poolWarningPercent ({warning})"
            ));
        }
        if self.rearm_margin_percent >= self.quota_percent {
            return Err(format!(
                "rearmMarginPercent must be below quotaPercent ({})",
                self.quota_percent
            ));
        }
        Ok(())
    }
}

/// The persisted state, kept beside the policy. Never returned by the GET view.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct FiredState {
    /// Highest capacity level already alerted, per `pool:<name>` key.
    #[serde(default)]
    pub capacity: BTreeMap<String, u8>,
    /// Whether a near-full quota alert is currently raised, per
    /// `dataset:<name>` key.
    #[serde(default)]
    pub quota: BTreeMap<String, bool>,
    /// The last reported scrub-error detail, per `pool:<name>` key. A new
    /// detail re-alerts; a clean scrub clears it.
    #[serde(default)]
    pub scrub: BTreeMap<String, String>,
    /// The last alerted SMART self-test failure detail, per `<device>:<kind>`
    /// key (FR-DHK-07). A new failed result re-alerts; a pass clears it.
    #[serde(default)]
    pub smart_selftest: BTreeMap<String, String>,
    /// Scheduled disaster-recovery config backup failure latch (FR-CFG-08).
    #[serde(default)]
    pub config_backup: ConfigBackupFired,
}

/// The hysteresis state for the scheduled config backup: a failure alerts only
/// after `CONFIG_BACKUP_FAILURE_THRESHOLD` consecutive failed runs, and a
/// success resets it. `last_run` de-duplicates an evaluation within one
/// scheduler tick so a single failed run does not multiply its alert.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ConfigBackupFired {
    #[serde(default, rename = "lastRun")]
    pub last_run: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default)]
    pub failures: u32,
    #[serde(default)]
    pub latched: bool,
}

/// Consecutive failed runs before the config backup alerts. The default run is
/// daily, so this is a two-day silence budget before the operator is paged.
pub const CONFIG_BACKUP_FAILURE_THRESHOLD: u32 = 2;

/// The outcome of evaluating one scheduled config backup run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigBackupStep {
    /// Whether to alert this tick (crossed the threshold from below).
    pub alert: bool,
    /// The state to persist.
    pub next: ConfigBackupFired,
}

/// Evaluate a scheduled config backup result with hysteresis.
///
/// `failed` is the run's outcome, `last_run` identifies the run (so a repeated
/// evaluation of the same run is a no-op) and `threshold` is the consecutive
/// failure count that raises the alert. A success re-arms immediately.
pub fn config_backup_step(
    failed: bool,
    last_run: Option<chrono::DateTime<chrono::Utc>>,
    previous: &ConfigBackupFired,
    threshold: u32,
) -> ConfigBackupStep {
    if last_run.is_some() && last_run == previous.last_run {
        return ConfigBackupStep {
            alert: false,
            next: previous.clone(),
        };
    }
    if !failed {
        return ConfigBackupStep {
            alert: false,
            next: ConfigBackupFired {
                last_run,
                failures: 0,
                latched: false,
            },
        };
    }
    let failures = previous.failures.saturating_add(1);
    let alert = !previous.latched && failures >= threshold;
    ConfigBackupStep {
        alert,
        next: ConfigBackupFired {
            last_run,
            failures,
            latched: previous.latched || alert,
        },
    }
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct Document {
    #[serde(default)]
    policy: Policy,
    #[serde(default)]
    state: FiredState,
}

/// The alert policy store. Persist-then-swap like every other state file.
pub struct Store {
    path: String,
    doc: Mutex<Document>,
}

impl Store {
    /// `path` may be empty for an in-memory store (tests).
    pub fn new(path: &str) -> Self {
        let mut store = Self {
            path: path.to_string(),
            doc: Mutex::new(Document::default()),
        };
        store.load();
        store
    }

    pub fn from_env() -> Self {
        Self::new(
            &std::env::var("ALERT_POLICY_CONFIG")
                .unwrap_or_else(|_| "/var/lib/naslos/alert-policy.json".to_string()),
        )
    }

    fn load(&mut self) {
        if self.path.is_empty() {
            return;
        }
        let Ok(data) = std::fs::read(&self.path) else {
            return;
        };
        match serde_json::from_slice::<Document>(&data) {
            Ok(doc) => *self.doc.lock().unwrap() = doc,
            Err(e) => tracing::warn!(
                "could not parse the alert policy {}: {e}; using defaults",
                self.path
            ),
        }
    }

    fn save(&self, doc: &Document) -> Result<(), String> {
        if self.path.is_empty() {
            return Ok(());
        }
        let mut data = serde_json::to_vec_pretty(doc)
            .map_err(|e| format!("encoding the alert policy: {e}"))?;
        data.push(b'\n');
        crate::chartsrepo::write_atomic(&self.path, &data, 0o600, 0o750)
    }

    pub fn policy(&self) -> Policy {
        self.doc.lock().unwrap().policy.clone()
    }

    /// Persist new thresholds. The fired state is preserved.
    pub fn update_policy(&self, policy: Policy) -> Result<(), String> {
        policy.validate()?;
        let mut guard = self.doc.lock().unwrap();
        let mut candidate = guard.clone();
        candidate.policy = policy;
        self.save(&candidate)?;
        *guard = candidate;
        Ok(())
    }

    /// Snapshot of the persisted fired state.
    pub fn fired(&self) -> FiredState {
        self.doc.lock().unwrap().state.clone()
    }

    /// Record a pool's newly reached capacity level.
    pub fn set_capacity(&self, key: &str, level: CapacityLevel) -> Result<(), String> {
        self.mutate(|doc| {
            doc.state.capacity.insert(key.to_string(), level.as_u8());
        })
    }

    /// Drop a pool's capacity key once it has fully re-armed and fallen to
    /// `None`, so a removed pool does not linger in the file.
    pub fn clear_capacity(&self, key: &str) -> Result<(), String> {
        self.mutate(|doc| {
            doc.state.capacity.remove(key);
        })
    }

    /// Set whether a dataset's near-full quota alert is raised.
    pub fn set_quota(&self, key: &str, fired: bool) -> Result<(), String> {
        self.mutate(|doc| {
            if fired {
                doc.state.quota.insert(key.to_string(), true);
            } else {
                doc.state.quota.remove(key);
            }
        })
    }

    /// Replace the scheduled config backup failure latch.
    pub fn set_config_backup(&self, next: ConfigBackupFired) -> Result<(), String> {
        self.mutate(|doc| {
            doc.state.config_backup = next;
        })
    }

    /// Record the scrub-error detail last alerted for a pool.
    pub fn set_scrub(&self, key: &str, detail: Option<&str>) -> Result<(), String> {
        self.mutate(|doc| match detail {
            Some(detail) => {
                doc.state.scrub.insert(key.to_string(), detail.to_string());
            }
            None => {
                doc.state.scrub.remove(key);
            }
        })
    }

    /// Record the last alerted SMART self-test failure detail for a disk/kind
    /// (FR-DHK-07). `None` clears the latch after a passing test.
    pub fn set_smart_selftest(&self, key: &str, detail: Option<&str>) -> Result<(), String> {
        self.mutate(|doc| match detail {
            Some(detail) => {
                doc.state
                    .smart_selftest
                    .insert(key.to_string(), detail.to_string());
            }
            None => {
                doc.state.smart_selftest.remove(key);
            }
        })
    }

    /// Apply a fired-state change. The in-memory latch is swapped **before**
    /// the flush, and a failed flush does not roll it back: if
    /// `ALERT_POLICY_CONFIG` is unwritable (full or read-only state volume) the
    /// change is lost on restart but the running process still remembers it,
    /// so the 60 s health tick does not re-alert the same condition every
    /// minute. The error is returned so the caller can log it.
    fn mutate<F: FnOnce(&mut Document)>(&self, change: F) -> Result<(), String> {
        let mut guard = self.doc.lock().unwrap();
        let mut candidate = guard.clone();
        change(&mut candidate);
        let saved = self.save(&candidate);
        *guard = candidate;
        saved
    }
}

/// Render the GET view. The fired state is internal and never exposed.
pub fn public_view(policy: &Policy) -> serde_json::Value {
    serde_json::json!({
        "category": "alerts",
        "enabled": policy.enabled,
        "poolWarningPercent": policy.pool_warning_percent,
        "poolCriticalPercent": policy.pool_critical_percent,
        "poolEmergencyPercent": policy.pool_emergency_percent,
        "quotaPercent": policy.quota_percent,
        "rearmMarginPercent": policy.rearm_margin_percent,
    })
}

/// The result of one capacity evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapacityStep {
    /// The level to alert now, if a new threshold was crossed.
    pub alert: Option<CapacityLevel>,
    /// The latched level after this evaluation (persist this).
    pub latched: CapacityLevel,
}

/// Evaluate one pool's usage against the ascending thresholds with hysteresis.
///
/// - A usage at/above the highest reached threshold alerts once at that level
///   (lower levels are latched, so a jump does not emit several alerts).
/// - A usage that falls below the latched level's threshold minus the margin
///   re-arms down to the level its usage now supports.
/// - Anything inside the margin band keeps the latch, so it does not re-fire.
pub fn capacity_step(
    usage_percent: f64,
    thresholds: [u8; 3],
    latched: u8,
    margin: u8,
) -> CapacityStep {
    let current = reached_level(usage_percent, &thresholds);
    let latched_level = CapacityLevel::from_u8(latched);
    if current > latched_level {
        return CapacityStep {
            alert: Some(current),
            latched: current,
        };
    }
    if current < latched_level {
        // Re-arm only once usage is below the latched threshold's margin. The
        // floor is kept at least 1 % so an invalid hand-edited margin still
        // re-arms at 0 % usage instead of latching forever.
        let index = latched_level.as_u8() as usize - 1;
        let floor = (thresholds[index].saturating_sub(margin)).max(1) as f64;
        if usage_percent < floor {
            return CapacityStep {
                alert: None,
                latched: current,
            };
        }
    }
    CapacityStep {
        alert: None,
        latched: latched_level,
    }
}

/// The highest level whose threshold `usage_percent` reaches.
fn reached_level(usage_percent: f64, thresholds: &[u8; 3]) -> CapacityLevel {
    if usage_percent >= thresholds[2] as f64 {
        CapacityLevel::Emergency
    } else if usage_percent >= thresholds[1] as f64 {
        CapacityLevel::Critical
    } else if usage_percent >= thresholds[0] as f64 {
        CapacityLevel::Warning
    } else {
        CapacityLevel::None
    }
}

/// One near-full quota decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuotaStep {
    /// Whether to alert this tick.
    pub alert: bool,
    /// Whether the alert stays latched after this tick.
    pub fired: bool,
}

/// Evaluate whether a quota is near full, with the same re-arm margin.
///
/// `used` and `quota` are bytes. A zero quota is never near-full.
pub fn quota_step(used: u64, quota: u64, threshold: u8, margin: u8, fired: bool) -> QuotaStep {
    if quota == 0 {
        return QuotaStep {
            alert: false,
            fired: false,
        };
    }
    let percent = (used as f64 / quota as f64) * 100.0;
    if !fired && percent >= threshold as f64 {
        return QuotaStep {
            alert: true,
            fired: true,
        };
    }
    // Keep the re-arm floor at least 1 % so an invalid hand-edited margin still
    // re-arms at 0 % usage instead of latching forever.
    let floor = threshold.saturating_sub(margin).max(1) as f64;
    if fired && percent < floor {
        return QuotaStep {
            alert: false,
            fired: false,
        };
    }
    QuotaStep {
        alert: false,
        fired,
    }
}

/// A finished scrub's error detail, or `None` when the scan is not a finished
/// scrub or the scrub found no errors.
///
/// `zpool status` prints a completed scrub as `scrub repaired 0B in … with 0
/// errors on …`; an error count other than zero (or a scan that reports
/// errors without the `with N errors` phrase) is an error report. A scrub
/// that is still running, a cancelled (`scrub canceled on …`) or paused
/// (`scrub paused …`) scrub, or a pool that only ever resilvered yields
/// `None`: only a completed `scrub repaired`/`scrub finished` outcome is
/// error-bearing, so an interrupted scrub never claims the disks are bad.
pub fn scrub_error_detail(scan: &str) -> Option<String> {
    let scan = scan.trim();
    if scan.is_empty() {
        return None;
    }
    let lower = scan.to_ascii_lowercase();
    if lower.contains("scrub in progress") || lower.contains("resilver in progress") {
        return None;
    }
    // A cancelled or paused scrub did not report an outcome; treating its
    // scan line as an error report would falsely claim the disks are bad.
    if lower.starts_with("scrub canceled")
        || lower.starts_with("scrub cancelled")
        || lower.starts_with("scrub paused")
    {
        return None;
    }
    if !(lower.starts_with("scrub ")
        || lower.contains("scrub repaired")
        || lower.contains("scrub finished"))
    {
        return None;
    }
    if scrub_has_zero_errors(&lower) {
        return None;
    }
    Some(scan.to_string())
}

/// Whether a scrub scan line carries `with 0 errors` (possibly followed by a
/// timestamp). Any other count, or a missing count, is not clean.
fn scrub_has_zero_errors(lower: &str) -> bool {
    match lower.rsplit_once("with ") {
        Some((_, tail)) => {
            let mut parts = tail.split_whitespace();
            matches!(parts.next(), Some("0")) && matches!(parts.next(), Some("errors"))
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thresholds_are_validated() {
        assert!(Policy::default().validate().is_ok());
        let mut p = Policy {
            pool_critical_percent: 80,
            ..Default::default()
        };
        assert!(p.validate().is_err(), "equal thresholds must be refused");
        p = Policy {
            pool_emergency_percent: 101,
            ..Default::default()
        };
        assert!(p.validate().is_err());
        p = Policy {
            quota_percent: 0,
            ..Default::default()
        };
        assert!(p.validate().is_err());
    }

    #[test]
    fn the_rearm_margin_must_be_below_the_lowest_threshold_and_quota() {
        // 1/2/3 with a margin of 5 is a valid ladder but the margin would make
        // the re-arm floor negative, so it must be refused.
        let p = Policy {
            pool_warning_percent: 1,
            pool_critical_percent: 2,
            pool_emergency_percent: 3,
            quota_percent: 90,
            rearm_margin_percent: 5,
            ..Default::default()
        };
        assert!(p.validate().is_err(), "margin above warning must fail");

        // The same margin is fine when below both the warning threshold and the
        // quota threshold.
        let p = Policy {
            rearm_margin_percent: 4,
            ..Default::default()
        };
        assert!(p.validate().is_ok());

        // A margin below the pool warning but at/above the quota is refused.
        let p = Policy {
            quota_percent: 5,
            rearm_margin_percent: 5,
            ..Default::default()
        };
        assert!(p.validate().is_err(), "margin at quota must fail");
    }

    #[test]
    fn config_backup_alerts_only_after_the_threshold_and_rearms_on_success() {
        use chrono::TimeZone;
        let run = |h| chrono::Utc.with_ymd_and_hms(2026, 1, 5, h, 0, 0).unwrap();
        let mut state = ConfigBackupFired::default();

        // First failure: record, but do not alert (below the 2 threshold).
        let step = config_backup_step(true, Some(run(1)), &state, 2);
        assert!(!step.alert, "the first failure must not alert");
        assert_eq!(step.next.failures, 1);
        assert!(!step.next.latched);
        state = step.next;

        // Re-evaluating the same run is a no-op even if it is a failure.
        let step = config_backup_step(true, Some(run(1)), &state, 2);
        assert!(!step.alert);
        assert_eq!(step.next, state);
        state = step.next;

        // Second consecutive failure crosses the threshold: alert once.
        let step = config_backup_step(true, Some(run(2)), &state, 2);
        assert!(step.alert, "the second consecutive failure alerts");
        assert!(step.next.latched);
        state = step.next;

        // A third failure stays latched: no duplicate.
        let step = config_backup_step(true, Some(run(3)), &state, 2);
        assert!(!step.alert, "a latched failure does not re-alert");
        state = step.next;

        // A success re-arms.
        let step = config_backup_step(false, Some(run(4)), &state, 2);
        assert!(!step.alert);
        assert_eq!(step.next.failures, 0);
        assert!(!step.next.latched);
        state = step.next;

        // A failure after re-arming counts again from zero.
        let step = config_backup_step(true, Some(run(5)), &state, 2);
        assert!(!step.alert);
        assert_eq!(step.next.failures, 1);
    }

    #[test]
    fn capacity_alerts_once_at_the_highest_crossed_threshold() {
        let limits = [80, 90, 95];
        // Below every threshold: nothing.
        let step = capacity_step(79.9, limits, 0, 5);
        assert_eq!(step.alert, None);
        assert_eq!(step.latched, CapacityLevel::None);

        // Crossing 80 fires warning.
        let step = capacity_step(80.0, limits, 0, 5);
        assert_eq!(step.alert, Some(CapacityLevel::Warning));
        assert_eq!(step.latched, CapacityLevel::Warning);

        // Still on warning: no repeat.
        assert_eq!(capacity_step(85.0, limits, 1, 5).alert, None);

        // A jump to 96 fires emergency only; warning/critical are latched.
        let step = capacity_step(96.0, limits, 0, 5);
        assert_eq!(step.alert, Some(CapacityLevel::Emergency));
        assert_eq!(step.latched, CapacityLevel::Emergency);
    }

    #[test]
    fn capacity_hysteresis_rearms_only_below_the_margin() {
        let limits = [80, 90, 95];
        // Latched emergency (95); 90 is inside the 5 % band (95-5=90) so it
        // does not re-arm yet.
        let step = capacity_step(90.0, limits, 3, 5);
        assert_eq!(step.alert, None);
        assert_eq!(step.latched, CapacityLevel::Emergency);

        // Below 90 re-arms, dropping to critical's level (85>=80 but <90 -> warning).
        let step = capacity_step(84.0, limits, 3, 5);
        assert_eq!(step.alert, None);
        assert_eq!(step.latched, CapacityLevel::Warning);

        // Rising back over 85 fires critical again.
        let step = capacity_step(91.0, limits, 1, 5);
        assert_eq!(step.alert, Some(CapacityLevel::Critical));

        // Fully re-armed and dropped under warning.
        let step = capacity_step(70.0, limits, 2, 5);
        assert_eq!(step.alert, None);
        assert_eq!(step.latched, CapacityLevel::None);
    }

    #[test]
    fn cancelled_and_paused_scrubs_are_not_errors() {
        // A cancelled scrub has no error count and is not "in progress"; it
        // must not be reported as a scrub error.
        assert!(scrub_error_detail("scrub canceled on Sun Jan  4 01:00:00 2026").is_none());
        assert!(scrub_error_detail("scrub cancelled on Sun Jan  4 01:00:00 2026").is_none());
        assert!(
            scrub_error_detail("scrub paused at 12.5% done on Sun Jan  4 01:00:00 2026").is_none()
        );
        // A finished scrub with real errors still reports.
        assert!(scrub_error_detail(
            "scrub repaired 4K in 00:10:00 with 3 errors on Mon Jan  5 02:00:00 2026"
        )
        .is_some());
    }

    #[test]
    fn quota_near_full_alerts_once_and_rearms() {
        // 90 % of 1000 is 900.
        assert_eq!(
            quota_step(899, 1000, 90, 5, false),
            QuotaStep {
                alert: false,
                fired: false
            }
        );
        let step = quota_step(900, 1000, 90, 5, false);
        assert!(step.alert && step.fired);
        // Still near full: no repeat.
        let step = quota_step(950, 1000, 90, 5, true);
        assert!(!step.alert && step.fired);
        // Inside the 5 % band (900-50=850): stays latched.
        let step = quota_step(860, 1000, 90, 5, true);
        assert!(!step.alert && step.fired);
        // Below 85 %: re-arms and can fire again.
        let step = quota_step(840, 1000, 90, 5, true);
        assert!(!step.alert && !step.fired);
        let step = quota_step(920, 1000, 90, 5, false);
        assert!(step.alert);
        // No quota never alerts.
        assert_eq!(
            quota_step(10, 0, 90, 5, false),
            QuotaStep {
                alert: false,
                fired: false
            }
        );
    }

    #[test]
    fn scrub_errors_are_detected_from_the_scan_line() {
        assert!(scrub_error_detail(
            "scrub repaired 0B in 00:00:05 with 0 errors on Sun Jan  4 01:00:00 2026"
        )
        .is_none());
        assert!(scrub_error_detail(
            "scrub repaired 128K in 01:02:03 with 0 errors on Mon Jan  5 02:00:00 2026"
        )
        .is_none());
        // Still running.
        assert!(scrub_error_detail("scrub in progress since Sun Jan  4 01:00:00 2026").is_none());
        // Never scrubbed.
        assert!(scrub_error_detail(
            "resilvered 1.2T in 02:00:00 with 0 errors on Sun Jan  4 01:00:00 2026"
        )
        .is_none());
        // Repaired bytes with real errors.
        let detail = scrub_error_detail(
            "scrub repaired 4K in 00:10:00 with 3 errors on Mon Jan  5 02:00:00 2026",
        )
        .expect("errors");
        assert!(detail.contains("3 errors"));
        // A scan that does not state a count is not treated as clean.
        assert!(
            scrub_error_detail("scrub finished on Mon Jan  5 02:00:00 2026 with errors").is_some()
        );
    }

    #[test]
    fn the_store_round_trips_policy_and_fired_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("alert-policy.json");
        let store = Store::new(path.to_str().unwrap());
        store
            .update_policy(Policy {
                pool_warning_percent: 75,
                ..Default::default()
            })
            .unwrap();
        store
            .set_capacity("pool:tank", CapacityLevel::Critical)
            .unwrap();
        store.set_quota("dataset:tank/media", true).unwrap();
        store.set_scrub("pool:tank", Some("3 errors")).unwrap();

        // A fresh store reads the persisted file.
        let reloaded = Store::new(path.to_str().unwrap());
        assert_eq!(reloaded.policy().pool_warning_percent, 75);
        let fired = reloaded.fired();
        assert_eq!(fired.capacity.get("pool:tank"), Some(&2));
        assert_eq!(fired.quota.get("dataset:tank/media"), Some(&true));
        assert_eq!(
            fired.scrub.get("pool:tank").map(String::as_str),
            Some("3 errors")
        );

        reloaded.set_quota("dataset:tank/media", false).unwrap();
        reloaded.set_scrub("pool:tank", None).unwrap();
        let fired = reloaded.fired();
        assert!(!fired.quota.contains_key("dataset:tank/media"));
        assert!(!fired.scrub.contains_key("pool:tank"));
    }

    #[test]
    fn a_bad_save_leaves_the_stored_policy_unchanged() {
        let store = Store::new("");
        let before = store.policy();
        assert!(store
            .update_policy(Policy {
                pool_warning_percent: 0,
                ..Default::default()
            })
            .is_err());
        assert_eq!(store.policy(), before);
    }

    #[test]
    fn a_failed_save_still_updates_the_in_memory_latch() {
        // A path inside a directory that cannot be created makes the save fail.
        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join("blocked");
        std::fs::write(&blocked, b"not a directory").unwrap();
        let path = blocked.join("alert-policy.json");
        let store = Store::new(path.to_str().unwrap());

        // The write fails, but the latch must still hold so the health tick does
        // not re-alert the same condition every minute.
        assert!(store
            .set_capacity("pool:tank", CapacityLevel::Critical)
            .is_err());
        assert_eq!(
            store.fired().capacity.get("pool:tank").copied(),
            Some(2),
            "the in-memory latch must survive an unwritable state volume"
        );
        assert!(store.set_quota("dataset:tank/media", true).is_err());
        assert_eq!(
            store.fired().quota.get("dataset:tank/media").copied(),
            Some(true)
        );
        assert!(store.set_scrub("pool:tank", Some("3 errors")).is_err());
        assert_eq!(
            store.fired().scrub.get("pool:tank").map(String::as_str),
            Some("3 errors")
        );
        assert!(store
            .set_smart_selftest(
                "/dev/sda:short",
                Some("short self-test failed: read failure")
            )
            .is_err());
        assert_eq!(
            store
                .fired()
                .smart_selftest
                .get("/dev/sda:short")
                .map(String::as_str),
            Some("short self-test failed: read failure")
        );
        // The reload from an unwritable path yields an empty state, proving the
        // latch lives only in memory (and the caller logged the failed save).
        let reloaded = Store::new(path.to_str().unwrap());
        assert!(!reloaded.fired().capacity.contains_key("pool:tank"));
    }

    #[test]
    fn the_public_view_never_includes_fired_state() {
        let policy = Policy::default();
        let view = public_view(&policy).to_string();
        assert!(view.contains("\"category\":\"alerts\""));
        assert!(!view.contains("fired"));
        assert!(!view.contains("scrub"));
    }
}
