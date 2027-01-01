//! Scheduled SMART self-tests (FR-DHK-07).
//!
//! A short test runs weekly and a long test monthly, both editable from the
//! API-owned node settings store (D1). The scheduler never starts a test while
//! a pool is scrubbing or resilvering, never overlaps a test on the same disk,
//! and catches up at most one missed occurrence after a restart (it runs when a
//! scheduled time has passed since the last start, so a long downtime does not
//! burst every missed week into one tick).
//!
//! Tests run on the device and report later, so "in progress" is bookkeeping:
//! starting a test records a [`PendingTest`], and a later tick reads the agent's
//! self-test log to record the result. The outcome is shown in Disk Health and
//! a completed failure is alerted once by the health watcher through the shared
//! alert-policy latches ([`crate::alert_policy::Store`]).
//!
//! Everything that decides *whether* to start is pure and unit-tested without
//! an agent: cadence due math, the scrub/resilver block, the standby skip and
//! the per-disk no-overlap rule.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Datelike, Duration as ChronoDuration, NaiveDate, TimeZone, Utc};
use serde::{Deserialize, Serialize};

use crate::agent::{Pool, PoolScan};
use crate::node_settings::SmartSelfTestSettings;
use crate::state::AppState;

/// After a start, a poll within this window is treated as "still starting"
/// rather than a stale completed log entry. The real interval is minutes, so
/// this only guards a pathological immediate poll.
pub const START_GRACE: ChronoDuration = ChronoDuration::minutes(3);
/// A short self-test should finish within an hour; a long test can take most of
/// a day. A pending test older than this is abandoned (not alerted) so a disk
/// that never reports cannot block its schedule forever.
pub const SHORT_MAX: ChronoDuration = ChronoDuration::hours(2);
pub const LONG_MAX: ChronoDuration = ChronoDuration::hours(48);

/// One completed (or attempted) self-test outcome.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Outcome {
    /// `"short"` or `"long"`.
    pub kind: String,
    /// `"completed"`, `"in progress"` or `"unknown"` (a timed-out start).
    pub status: String,
    /// `true` only for a completed, non-failing test.
    pub passed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hours: Option<u64>,
    /// The device's own result text, for display.
    #[serde(default)]
    pub result: String,
    pub finished_at: DateTime<Utc>,
}

/// Snapshot of the device's self-test log for one kind at start time, used to
/// prove that a terminal entry belongs to the run we just started even when
/// power-on hours are unavailable or unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestLogBaseline {
    /// Ordered fingerprints (newest first) of every matching-kind entry seen at
    /// start time. Comparing the full ordered sequence detects a new entry even
    /// when the log is at its 21-entry cap and the count no longer changes, and
    /// keeps repeated identical entries distinguishable by multiplicity/order.
    #[serde(default)]
    pub fingerprints: Vec<String>,
    /// Set once polling observes this kind's test reported as in progress. When
    /// the log later leaves the in-progress state with the newest matching
    /// entry completed, this proves the new run finished even if all 21 log
    /// fingerprints are identical to the start snapshot.
    #[serde(default)]
    pub saw_in_progress: bool,
}

impl TestLogBaseline {
    fn capture(log: &crate::agent::SelfTestLog, kind: &str) -> Option<Self> {
        if !log.available {
            return None;
        }
        let fingerprints: Vec<String> = log
            .entries
            .iter()
            .filter(|entry| entry.kind == kind)
            .map(|entry| {
                format!(
                    "{}|{}|{}|{:?}|{}",
                    entry.kind, entry.status, entry.passed, entry.hours, entry.result
                )
            })
            .collect();
        Some(Self {
            fingerprints,
            saw_in_progress: false,
        })
    }

    fn changed(&self, log: &crate::agent::SelfTestLog, kind: &str) -> bool {
        match Self::capture(log, kind) {
            Some(current) => current.fingerprints != self.fingerprints,
            None => false,
        }
    }
}

/// Whether `log` currently shows a self-test of `kind` in progress.
pub(crate) fn selftest_observed_in_progress(log: &crate::agent::SelfTestLog, kind: &str) -> bool {
    match running_kind(log) {
        Some(running) => running == kind,
        None => log.in_progress,
    }
}

/// Capture the pre-start self-test log baseline for `kind`. An unavailable or
/// unreadable log yields `None` so callers can fail safe instead of recording
/// an empty baseline that would make every old entry look new.
pub(crate) fn capture_selftest_baseline(
    log: &crate::agent::SelfTestLog,
    kind: &str,
) -> Option<TestLogBaseline> {
    TestLogBaseline::capture(log, kind)
}

/// A test the scheduler has started and not yet seen finish.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingTest {
    /// `"short"` or `"long"`.
    pub kind: String,
    pub started_at: DateTime<Utc>,
    /// The disk's power-on hours when the test was started, when reported. A log
    /// entry older than this is a previous test, not this run's result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_hours: Option<u64>,
}

/// Per-disk scheduler state: what was last started and the last result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskState {
    pub device: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_short_started: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_long_started: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_short: Option<Outcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_long: Option<Outcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<PendingTest>,
    /// Self-test log snapshot captured before the pending test was started.
    /// Kept beside `pending` so `PendingTest`'s public shape stays unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_baseline: Option<TestLogBaseline>,
}

impl DiskState {
    fn new(device: &str) -> Self {
        Self {
            device: device.to_string(),
            ..Default::default()
        }
    }
}

/// Why a disk was or was not started this tick. A pure decision, so the rules
/// are unit-tested without an agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartDecision {
    /// Start a short test.
    Short,
    /// Start a long test.
    Long,
    /// A test is already pending on this disk (no overlap).
    SkipPending,
    /// A pool is scrubbing or resilvering.
    SkipScrub,
    /// The disk is asleep and `skipStandby` is set.
    SkipStandby,
    /// No test is due.
    NotDue,
}

/// Parse a weekly `"Day HH:MM"` value into `(weekday_index, hour, minute)` where
/// weekday 0 is Monday. UTC, matching the shared scheduler conventions.
pub fn parse_weekly(text: &str) -> Result<(u32, u32, u32), String> {
    let parts: Vec<&str> = text.split_whitespace().collect();
    if parts.len() != 2 {
        return Err("shortRunAt must be \"Day HH:MM\" in UTC (e.g. Sun 02:00)".to_string());
    }
    let days = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
    let day = days
        .iter()
        .position(|name| name.eq_ignore_ascii_case(&parts[0].to_lowercase()))
        .ok_or_else(|| {
            "shortRunAt weekday must be one of Mon Tue Wed Thu Fri Sat Sun".to_string()
        })? as u32;
    let (hour, minute) = parse_hhmm(parts[1])
        .ok_or_else(|| "shortRunAt time must be HH:MM in UTC (e.g. Sun 02:00)".to_string())?;
    Ok((day, hour, minute))
}

/// Parse a monthly `"Day HH:MM"` value into `(day_of_month, hour, minute)`.
pub fn parse_monthly(text: &str) -> Result<(u32, u32, u32), String> {
    let parts: Vec<&str> = text.split_whitespace().collect();
    if parts.len() != 2 {
        return Err("longRunAt must be \"Day HH:MM\" in UTC (e.g. 1 03:00)".to_string());
    }
    let day: u32 = parts[0]
        .parse()
        .map_err(|_| "longRunAt day must be a number from 1 to 28".to_string())?;
    if !(1..=28).contains(&day) {
        return Err("longRunAt day must be a number from 1 to 28".to_string());
    }
    let (hour, minute) = parse_hhmm(parts[1])
        .ok_or_else(|| "longRunAt time must be HH:MM in UTC (e.g. 1 03:00)".to_string())?;
    Ok((day, hour, minute))
}

fn parse_hhmm(text: &str) -> Option<(u32, u32)> {
    if text.len() != 5 {
        return None;
    }
    let (h, m) = text.split_once(':')?;
    let hour: u32 = h.parse().ok()?;
    let minute: u32 = m.parse().ok()?;
    if hour > 23 || minute > 59 {
        return None;
    }
    Some((hour, minute))
}

/// The most recent weekly occurrence at or before `now`, or `None` when the
/// value does not parse (the scheduler skips rather than guessing).
pub fn last_weekly_occurrence(run_at: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let (weekday, hour, minute) = parse_weekly(run_at).ok()?;
    let today = now.date_naive();
    // 0 = Monday in `Weekday::num_days_from_monday`.
    let today_index = today.weekday().num_days_from_monday();
    let mut delta = (today_index as i64 - weekday as i64).rem_euclid(7);
    let mut candidate = at(today, hour, minute);
    if candidate > now && delta == 0 {
        // Today's slot is later today; step back a week.
        delta = 7;
    }
    if delta > 0 {
        candidate = at(today - ChronoDuration::days(delta), hour, minute);
    }
    if candidate <= now {
        Some(candidate)
    } else {
        // `at` clamped to `now` above can only shadow a broken date; fall back.
        Some(candidate - ChronoDuration::days(7))
    }
}

/// The most recent monthly occurrence at or before `now`.
pub fn last_monthly_occurrence(run_at: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let (day, hour, minute) = parse_monthly(run_at).ok()?;
    let this_month = date_in_month(now.year(), now.month(), day, hour, minute)?;
    if this_month <= now {
        return Some(this_month);
    }
    let (year, month) = if now.month() == 1 {
        (now.year() - 1, 12)
    } else {
        (now.year(), now.month() - 1)
    };
    date_in_month(year, month, day, hour, minute)
}

fn at(date: NaiveDate, hour: u32, minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(date.year(), date.month(), date.day(), hour, minute, 0)
        .single()
        .unwrap_or_else(Utc::now)
}

fn date_in_month(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> Option<DateTime<Utc>> {
    // `day` is capped at 28 by validation, so every month has it.
    Utc.with_ymd_and_hms(year, month, day, hour, minute, 0)
        .single()
}

/// Whether a scheduled occurrence has passed since `last_started` (or ever, for
/// a never-run disk). This is the catch-up rule: only the most recent missed
/// occurrence counts, so a long downtime runs the test once, not once per missed
/// period.
pub fn is_due(last_started: Option<DateTime<Utc>>, occurrence: Option<DateTime<Utc>>) -> bool {
    match (occurrence, last_started) {
        (Some(when), Some(last)) => when > last,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

/// Whether any pool is mid-scrub or mid-resilver.
pub fn scrub_or_resilver_running(health: &[crate::agent::PoolHealth]) -> bool {
    health
        .iter()
        .any(|pool| scan_running(pool.scan_status.as_ref()))
}

fn scan_running(scan: Option<&PoolScan>) -> bool {
    scan.map(|s| {
        s.in_progress
            && (s.function.eq_ignore_ascii_case("scrub")
                || s.function.eq_ignore_ascii_case("resilver"))
    })
    .unwrap_or(false)
}

/// The pure start decision for one disk.
///
/// Order matters: a pending test wins over everything (no overlap), then a
/// running scrub/resilver blocks a new test, then standby with `skipStandby`,
/// then the due cadence (long before short, so a long test is not immediately
/// shadowed by a short one).
pub fn decide_start(
    pending: Option<&PendingTest>,
    scrub_running: bool,
    standby: bool,
    settings: &SmartSelfTestSettings,
    long_due: bool,
    short_due: bool,
    now: DateTime<Utc>,
) -> StartDecision {
    if let Some(pending) = pending {
        let limit = if pending.kind == "long" {
            LONG_MAX
        } else {
            SHORT_MAX
        };
        if now - pending.started_at < limit {
            return StartDecision::SkipPending;
        }
        // A stale pending entry is abandoned but not a failure; fall through so
        // the schedule can catch up.
    }
    if scrub_running && settings.skip_during_scrub {
        return StartDecision::SkipScrub;
    }
    if standby && settings.skip_standby {
        return StartDecision::SkipStandby;
    }
    if long_due {
        return StartDecision::Long;
    }
    if short_due {
        return StartDecision::Short;
    }
    StartDecision::NotDue
}

/// The in-memory + persisted scheduler state. Persist-then-swap like every other
/// store; a corrupt file is copied aside and mutations are refused.
pub struct Store {
    path: String,
    entries: Mutex<BTreeMap<String, DiskState>>,
    loaded: AtomicBool,
    load_error: Mutex<Option<String>>,
}

impl Store {
    /// `path` may be empty for an in-memory store (tests).
    pub fn new(path: &str) -> Self {
        let store = Self {
            path: path.to_string(),
            entries: Mutex::new(BTreeMap::new()),
            loaded: AtomicBool::new(path.is_empty()),
            load_error: Mutex::new(None),
        };
        store.load();
        store
    }

    pub fn from_env() -> Self {
        Self::new(
            &std::env::var("SMART_SELFTEST_STATE")
                .unwrap_or_else(|_| "/var/lib/naslos/smart-selftest.json".to_string()),
        )
    }

    pub fn loaded(&self) -> bool {
        self.loaded.load(Ordering::SeqCst)
    }

    pub fn load_error(&self) -> Option<String> {
        self.load_error.lock().unwrap().clone()
    }

    pub fn require_loaded(&self) -> Result<(), String> {
        if self.loaded() {
            Ok(())
        } else {
            Err(self.load_error().clone().unwrap_or_else(|| {
                format!("the SMART self-test store {} is unavailable", self.path)
            }))
        }
    }

    fn load(&self) {
        if self.path.is_empty() {
            return;
        }
        let data = match std::fs::read(&self.path) {
            Ok(data) => data,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.loaded.store(true, Ordering::SeqCst);
                return;
            }
            Err(e) => {
                let message = format!("reading the SMART self-test store {}: {e}", self.path);
                *self.load_error.lock().unwrap() = Some(message);
                return;
            }
        };
        match serde_json::from_slice::<Vec<DiskState>>(&data) {
            Ok(list) => {
                let mut guard = self.entries.lock().unwrap();
                for entry in list {
                    if !entry.device.is_empty() {
                        guard.insert(entry.device.clone(), entry);
                    }
                }
                self.loaded.store(true, Ordering::SeqCst);
            }
            Err(e) => {
                let backup = match crate::shares::backup_corrupt_store(&self.path, &data) {
                    Ok(path) => format!(" (backup saved to {})", path.display()),
                    Err(backup_error) => format!(" ({backup_error})"),
                };
                let message = format!(
                    "the SMART self-test store {} is corrupt: {e}{backup}; results will not be recorded until it is repaired",
                    self.path
                );
                *self.load_error.lock().unwrap() = Some(message);
            }
        }
    }

    pub fn list(&self) -> Vec<DiskState> {
        self.entries.lock().unwrap().values().cloned().collect()
    }

    pub fn get(&self, device: &str) -> Option<DiskState> {
        self.entries.lock().unwrap().get(device).cloned()
    }

    /// Replace one disk's state atomically.
    pub fn put(&self, state: DiskState) -> Result<(), String> {
        self.require_loaded()?;
        let mut guard = self.entries.lock().unwrap();
        let mut candidate = guard.clone();
        candidate.insert(state.device.clone(), state);
        self.persist(&candidate)?;
        *guard = candidate;
        Ok(())
    }

    /// Read-modify-write one disk, creating it when absent.
    pub fn update<F>(&self, device: &str, change: F) -> Result<DiskState, String>
    where
        F: FnOnce(&mut DiskState),
    {
        self.require_loaded()?;
        let mut guard = self.entries.lock().unwrap();
        let mut candidate = guard.clone();
        let entry = candidate
            .entry(device.to_string())
            .or_insert_with(|| DiskState::new(device));
        change(entry);
        let updated = entry.clone();
        self.persist(&candidate)?;
        *guard = candidate;
        Ok(updated)
    }

    fn persist(&self, guard: &BTreeMap<String, DiskState>) -> Result<(), String> {
        if self.path.is_empty() {
            return Ok(());
        }
        let list: Vec<&DiskState> = guard.values().collect();
        let mut data = serde_json::to_vec_pretty(&list)
            .map_err(|e| format!("encoding the SMART self-test store {}: {e}", self.path))?;
        data.push(b'\n');
        crate::chartsrepo::write_atomic(&self.path, &data, 0o600, 0o750)
    }
}

/// The scheduler interval (a self-test is a slow, low-frequency action).
fn interval_seconds() -> u64 {
    std::env::var("SMART_SELFTEST_INTERVAL_SECONDS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(900)
}

/// The poll delay: poll at most once a minute while a test is active on a
/// reported disk, otherwise sleep the full scheduler interval.
fn poll_delay(has_active_pending: bool, interval: std::time::Duration) -> std::time::Duration {
    if has_active_pending {
        interval.min(std::time::Duration::from_secs(60))
    } else {
        interval
    }
}

/// Run the scheduler forever: one catch-up tick at startup, then on an
/// interval. While a reported disk still has a pending test, poll at most once
/// a minute so a short test is caught in progress and reported promptly
/// instead of slipping between 15-minute ticks; when nothing active is pending
/// (or the disk disappeared), sleep the full interval. The catch-up tick starts
/// at most one test per disk (never a burst of every missed period), because a
/// due check compares only the most recent occurrence with the last start.
pub async fn run(state: Arc<AppState>) {
    let interval = std::time::Duration::from_secs(interval_seconds());
    let mut has_active_pending = tick_once(&state, Utc::now()).await;
    loop {
        tokio::time::sleep(poll_delay(has_active_pending, interval)).await;
        has_active_pending = tick_once(&state, Utc::now()).await;
    }
}

/// Expire stored pending markers past their kind's timeout unless `keep`
/// retains them (reported present disks, or all disks when health is
/// unavailable). Returns whether any non-expired pending marker remains.
fn expire_pending_markers<F>(state: &AppState, now: DateTime<Utc>, keep: F, reason: &str) -> bool
where
    F: Fn(&str) -> bool,
{
    let mut has_unexpired = false;
    for stored in state.smart_selftests.list() {
        let Some(pending) = stored.pending else {
            continue;
        };
        if keep(&stored.device) {
            has_unexpired = true;
            continue;
        }
        if now - pending.started_at < pending_timeout(&pending.kind) {
            has_unexpired = true;
            continue;
        }
        if let Err(e) = state.smart_selftests.update(&stored.device, |entry| {
            if let Some(pending) = entry.pending.take() {
                let outcome = Outcome {
                    kind: pending.kind.clone(),
                    status: "unknown".to_string(),
                    passed: false,
                    hours: None,
                    result: format!("{reason}; the self-test result is unknown"),
                    finished_at: now,
                };
                if pending.kind == "long" {
                    entry.last_long = Some(outcome);
                } else {
                    entry.last_short = Some(outcome);
                }
            }
            entry.pending_baseline = None;
        }) {
            tracing::warn!(
                "could not expire the orphaned SMART self-test marker for {}: {e}",
                stored.device
            );
        }
    }
    has_unexpired
}

/// One scheduler tick. Public for the tests and the startup catch-up. Returns
/// whether any disk present in the current health report still has a pending
/// test, which drives the fast-poll cadence.
pub async fn tick_once(state: &AppState, now: DateTime<Utc>) -> bool {
    let Some(agent) = state.agent.as_ref() else {
        return false;
    };
    // Fail closed: a corrupt or unwritable store cannot record a start or a
    // result. Starting tests anyway would re-issue every disk every tick, so
    // abort the tick and surface the reason once.
    if let Err(e) = state.smart_selftests.require_loaded() {
        tracing::warn!("SMART self-test scheduler paused: {e}");
        return false;
    }
    let settings = state.node_settings.smart_selftests();

    // Resolve the disks first. A transient health error must not drop an
    // active test's fast-poll cadence, but a persistent outage still expires
    // pending markers cleanly once past their timeout.
    let report = match agent.disk_health().await {
        Ok(report) => report,
        Err(_) => {
            return expire_pending_markers(
                state,
                now,
                |_| false,
                "the disk health report is unavailable",
            );
        }
    };
    let present: std::collections::HashSet<&str> = report
        .disks
        .iter()
        .map(|disk| disk.device.as_str())
        .collect();

    // Expire pending markers for disks the agent no longer reports, so an
    // unplugged/removed disk cannot pin the scheduler in fast-poll mode or
    // leave an orphaned pending entry forever.
    expire_pending_markers(
        state,
        now,
        |device| present.contains(device),
        "the device is no longer reported by the agent",
    );

    // Finish or time out any pending test before deciding new starts.
    for disk in &report.disks {
        let Some(existing) = state.smart_selftests.get(&disk.device) else {
            continue;
        };
        let Some(pending) = existing.pending.clone() else {
            continue;
        };
        match agent.self_test_log(&disk.device).await {
            Ok(log) => {
                let mut baseline = existing.pending_baseline.clone();
                if let Some(progress) = baseline.as_mut() {
                    if !progress.saw_in_progress
                        && selftest_observed_in_progress(&log, &pending.kind)
                    {
                        progress.saw_in_progress = true;
                        if let Err(e) = state.smart_selftests.update(&disk.device, |entry| {
                            if let Some(saved) = entry.pending_baseline.as_mut() {
                                saved.saw_in_progress = true;
                            }
                        }) {
                            tracing::warn!(
                                "could not record the in-progress SMART self-test state for {}: {e}",
                                disk.device
                            );
                        }
                    }
                }
                if let Some(outcome) =
                    evaluate_pending_with_baseline(&pending, baseline.as_ref(), &log, now)
                {
                    if let Err(e) = state.smart_selftests.update(&disk.device, |entry| {
                        let is_long = outcome.kind == "long";
                        if is_long {
                            entry.last_long = Some(outcome.clone());
                        } else {
                            entry.last_short = Some(outcome.clone());
                        }
                        entry.pending = None;
                        entry.pending_baseline = None;
                    }) {
                        tracing::warn!(
                            "could not record the SMART self-test result for {}: {e}",
                            disk.device
                        );
                    }
                } else if is_stale(&pending, now) {
                    // The device never reported a terminal entry; drop the
                    // pending marker so the schedule can catch up.
                    if let Err(e) = state.smart_selftests.update(&disk.device, |entry| {
                        entry.pending = None;
                        entry.pending_baseline = None;
                    }) {
                        tracing::warn!(
                            "could not clear the stale SMART self-test on {}: {e}",
                            disk.device
                        );
                    }
                }
            }
            Err(e) => {
                // A transient log-read failure keeps the pending test; only a
                // stale pending marker is cleared.
                if is_stale(&pending, now) {
                    if let Err(write_error) = state.smart_selftests.update(&disk.device, |entry| {
                        entry.pending = None;
                        entry.pending_baseline = None;
                    }) {
                        tracing::warn!(
                            "could not clear the stale SMART self-test on {}: {write_error}",
                            disk.device
                        );
                    }
                } else {
                    tracing::debug!(
                        "could not read the SMART self-test log for {}: {e}",
                        disk.device
                    );
                }
            }
        }
    }

    if !settings.enabled {
        return state
            .smart_selftests
            .list()
            .iter()
            .any(|entry| entry.pending.is_some() && present.contains(entry.device.as_str()));
    }

    // The scrub/resilver block is global: never start a test while any pool is
    // scanning. If the guard cannot be verified, fail closed and skip starts.
    let scrub_running = scrub_guard_blocks(agent, settings.skip_during_scrub).await;

    for disk in &report.disks {
        let state_for_disk = state.smart_selftests.get(&disk.device).unwrap_or_default();
        let long_due = is_due(
            state_for_disk.last_long_started,
            last_monthly_occurrence(&settings.long_run_at, now),
        );
        let short_due = is_due(
            state_for_disk.last_short_started,
            last_weekly_occurrence(&settings.short_run_at, now),
        );
        let decision = decide_start(
            state_for_disk.pending.as_ref(),
            scrub_running,
            disk.smart.standby,
            &settings,
            long_due,
            short_due,
            now,
        );
        let kind = match decision {
            StartDecision::Short => "short",
            StartDecision::Long => "long",
            _ => continue,
        };
        if !disk.smart.available && !disk.smart.standby {
            // A disk without SMART cannot run a test; skip quietly.
            continue;
        }
        // Record the previous newest self-test log entry before starting so a
        // later poll can prove the terminal entry belongs to this run even when
        // power-on hours are missing.
        let mut baseline = match agent.self_test_log(&disk.device).await {
            Ok(log) => match capture_selftest_baseline(&log, kind) {
                Some(baseline) => baseline,
                None => {
                    tracing::warn!(
                        "not starting the {} self-test on {}: its self-test log is unavailable, so the result could not be attributed",
                        kind,
                        disk.device
                    );
                    continue;
                }
            },
            Err(e) => {
                tracing::warn!(
                    "not starting the {} self-test on {}: could not read the self-test log baseline: {e}",
                    kind,
                    disk.device
                );
                continue;
            }
        };
        // Record the pending test *before* the agent call so a crash cannot
        // start the same test twice; `last_*_started` is only set on success so
        // a transient start failure retries next tick rather than losing a week.
        // If the pending marker cannot be persisted, fail closed and do NOT
        // start the test (otherwise it re-issues every tick on a broken store).
        if let Err(e) = state.smart_selftests.update(&disk.device, |entry| {
            entry.pending = Some(PendingTest {
                kind: kind.to_string(),
                started_at: now,
                start_hours: disk.smart.power_on_hours,
            });
            entry.pending_baseline = Some(baseline.clone());
        }) {
            tracing::warn!(
                "not starting the {} self-test on {}: could not persist the pending marker: {e}",
                kind,
                disk.device
            );
            continue;
        }
        let parsed =
            crate::agent::SelfTestKind::parse(kind).unwrap_or(crate::agent::SelfTestKind::Short);
        match agent
            .start_self_test(&disk.device, parsed, settings.skip_standby)
            .await
        {
            Ok(result) if result.started => {
                // Lightweight post-start probe: catch the test in progress at
                // start time so a short test that finishes before the next
                // scheduler tick still has `saw_in_progress` set. Probe errors
                // are ignored (the next tick or the fingerprint sequence still
                // applies).
                let mut saw_in_progress = baseline.saw_in_progress;
                if !saw_in_progress {
                    if let Ok(post_log) = agent.self_test_log(&disk.device).await {
                        if selftest_observed_in_progress(&post_log, kind) {
                            saw_in_progress = true;
                            baseline.saw_in_progress = true;
                        }
                    }
                }
                if let Err(e) = state.smart_selftests.update(&disk.device, |entry| {
                    if kind == "long" {
                        entry.last_long_started = Some(now);
                    } else {
                        entry.last_short_started = Some(now);
                    }
                    if saw_in_progress {
                        if let Some(saved) = entry.pending_baseline.as_mut() {
                            saved.saw_in_progress = true;
                        }
                    }
                }) {
                    tracing::warn!(
                        "started the {} self-test on {} but could not record the start time: {e}",
                        kind,
                        disk.device
                    );
                }
                tracing::info!("started {} SMART self-test on {}", kind, disk.device);
            }
            Ok(result) => {
                // The start was refused. It may still be running (a device in
                // standby normally refuses with `-n standby`, but a test started
                // by a previous process, or a condition bit, also lands here):
                // consult the log before discarding the pending marker, or a
                // restart loses track of a running test and the next pass can
                // never finalize it.
                let (running, running_baseline) = match agent.self_test_log(&disk.device).await {
                    Ok(log) => {
                        let running = running_kind(&log);
                        let baseline = running.as_ref().and_then(|kind| {
                            capture_selftest_baseline(&log, kind).map(|mut baseline| {
                                // Attaching to an already-running test proves
                                // this run was observed in progress.
                                baseline.saw_in_progress = true;
                                baseline
                            })
                        });
                        (running, baseline)
                    }
                    Err(_) => (None, None),
                };
                if let Some(running) = running {
                    tracing::info!(
                        "a {} self-test is already running on {}; keeping the pending marker",
                        running,
                        disk.device
                    );
                    if let Err(e) = state.smart_selftests.update(&disk.device, |entry| {
                        entry.pending = Some(PendingTest {
                            kind: running.clone(),
                            started_at: now,
                            start_hours: disk.smart.power_on_hours,
                        });
                        entry.pending_baseline = running_baseline.clone();
                        if running == "long" {
                            entry.last_long_started = Some(now);
                        } else {
                            entry.last_short_started = Some(now);
                        }
                    }) {
                        tracing::warn!(
                            "could not record the running self-test on {}: {e}",
                            disk.device
                        );
                    }
                } else {
                    tracing::info!(
                        "{} self-test on {} not started: {}",
                        kind,
                        disk.device,
                        result.message
                    );
                    if let Err(e) = state.smart_selftests.update(&disk.device, |entry| {
                        entry.pending = None;
                        entry.pending_baseline = None;
                    }) {
                        tracing::warn!(
                            "could not clear the pending marker for {}: {e}",
                            disk.device
                        );
                    }
                }
            }
            Err(e) => {
                tracing::warn!("{} self-test on {} failed to start: {e}", kind, disk.device);
                if let Err(write_error) = state.smart_selftests.update(&disk.device, |entry| {
                    entry.pending = None;
                    entry.pending_baseline = None;
                }) {
                    tracing::warn!(
                        "could not clear the pending marker for {}: {write_error}",
                        disk.device
                    );
                }
            }
        }
    }

    state
        .smart_selftests
        .list()
        .iter()
        .any(|entry| entry.pending.is_some() && present.contains(entry.device.as_str()))
}

/// Whether the scrub/resilver guard should block starting a test. Fails closed
/// (`true`) when `skip_during_scrub` is set and the agent cannot list pools or
/// read any pool's health.
async fn scrub_guard_blocks(agent: &crate::agent::Client, skip_during_scrub: bool) -> bool {
    if !skip_during_scrub {
        return false;
    }
    match agent.list_pools().await {
        Ok(pools) => scrub_running_from_pools(agent, &pools).await,
        Err(e) => {
            tracing::warn!(
                "SMART self-test scrub guard could not list pools ({e}); treating a scan as active and skipping starts"
            );
            true
        }
    }
}

async fn scrub_running_from_pools(agent: &crate::agent::Client, pools: &[Pool]) -> bool {
    for pool in pools {
        match agent.pool_health(&pool.name).await {
            Ok(health) => {
                if scrub_or_resilver_running(&[health]) {
                    return true;
                }
            }
            Err(e) => {
                tracing::warn!(
                    "SMART self-test scrub guard could not read health for pool {} ({e}); treating a scan as active and skipping starts",
                    pool.name
                );
                return true;
            }
        }
    }
    false
}

/// The maximum expected duration for a pending test kind.
pub fn pending_timeout(kind: &str) -> ChronoDuration {
    if kind == "long" {
        LONG_MAX
    } else {
        SHORT_MAX
    }
}

/// Whether a pending test has outlived its expected window.
pub fn is_stale(pending: &PendingTest, now: DateTime<Utc>) -> bool {
    now - pending.started_at >= pending_timeout(&pending.kind)
}

/// Evaluate a pending test against its self-test log. Returns `Some(outcome)`
/// when the test has finished (or a start produced no usable log and the grace
/// has elapsed), `None` while it is still running or within the start grace.
pub fn evaluate_pending(
    pending: &PendingTest,
    log: &crate::agent::SelfTestLog,
    now: DateTime<Utc>,
) -> Option<Outcome> {
    evaluate_pending_with_baseline(pending, None, log, now)
}

pub fn evaluate_pending_with_baseline(
    pending: &PendingTest,
    baseline: Option<&TestLogBaseline>,
    log: &crate::agent::SelfTestLog,
    now: DateTime<Utc>,
) -> Option<Outcome> {
    if now - pending.started_at < START_GRACE {
        return None;
    }
    // Search for a completed/terminal entry BEFORE the stale check: a real
    // failure first seen after the MAX window (a long test, or a poll gap) must
    // still finalize and alert, not be discarded as `unknown`.
    // A log entry from before this test started is a previous run, not this
    // one's result. With a start-time baseline, require either the ordered
    // fingerprint sequence of matching-kind entries to differ from the start
    // snapshot, or — when a full capped log holds only identical fingerprints —
    // that polling observed this kind's test in progress (`saw_in_progress`)
    // and the log is now out of progress with the newest matching entry
    // completed. If neither holds, stay pending so the run ages out as unknown
    // rather than guessing. Legacy pending records without a baseline only
    // match by known lifetime hours and never blindly pick an unknown-hour
    // entry.
    let matching: Vec<&crate::agent::SelfTestEntry> = log
        .entries
        .iter()
        .filter(|entry| entry.kind == pending.kind)
        .collect();
    let hours_ok = |entry: &&crate::agent::SelfTestEntry| match (entry.hours, pending.start_hours) {
        (Some(entry_hours), Some(start_hours)) => entry_hours >= start_hours,
        (None, Some(_)) => false,
        _ => true,
    };
    let entry = match baseline {
        Some(baseline) => {
            let changed = baseline.changed(log, &pending.kind);
            let completed_after_progress = baseline.saw_in_progress
                && !selftest_observed_in_progress(log, &pending.kind)
                && matching
                    .first()
                    .is_some_and(|entry| entry.status == "completed");
            if changed || completed_after_progress {
                matching
                    .first()
                    .copied()
                    // When both hours are known, still refuse an entry from
                    // before the start window.
                    .filter(|entry| match (entry.hours, pending.start_hours) {
                        (Some(entry_hours), Some(start_hours)) => entry_hours >= start_hours,
                        _ => true,
                    })
            } else {
                None
            }
        }
        None => match pending.start_hours {
            Some(_) => matching.iter().copied().find(|entry| hours_ok(entry)),
            None => None,
        },
    };
    // A running entry (or none yet) keeps the test pending; only a terminal
    // status ends it, so a mid-run poll never clears `pending` prematurely.
    if let Some(entry) = entry {
        if entry.status == "in progress" {
            return None;
        }
        if entry.status == "completed" {
            return Some(Outcome {
                kind: pending.kind.clone(),
                status: "completed".to_string(),
                passed: entry.passed,
                hours: entry.hours,
                result: entry.result.clone(),
                finished_at: now,
            });
        }
        // "Aborted by host" / "Interrupted (host reset)" / fatal errors are
        // terminal too: finalize them with their status instead of leaving the
        // pending marker to expire as `unknown` two hours later (and letting a
        // restart think nothing ran).
        if entry.status.starts_with("aborted")
            || entry.status.starts_with("interrupted")
            || entry.status.contains("fatal")
        {
            return Some(Outcome {
                kind: pending.kind.clone(),
                status: entry.status.clone(),
                passed: false,
                hours: entry.hours,
                result: entry.result.clone(),
                finished_at: now,
            });
        }
    }
    if is_stale(pending, now) {
        return Some(Outcome {
            kind: pending.kind.clone(),
            status: "unknown".to_string(),
            passed: false,
            hours: None,
            result: "the device did not report a completed self-test".to_string(),
            finished_at: now,
        });
    }
    // No terminal entry and not yet stale: keep polling.
    None
}

/// The kind of the self-test the device currently reports as running, if any.
///
/// The scheduler's start path trusts the start command's exit code, but a
/// device can be mid-test (e.g. started by a previous process, or the start
/// reported a condition bit) with no `pending` marker. Treat the log as the
/// source of truth so a restart cannot lose track of a running test.
pub fn running_kind(log: &crate::agent::SelfTestLog) -> Option<String> {
    log.entries
        .iter()
        .find(|entry| entry.status == "in progress")
        .map(|entry| entry.kind.clone())
}

/// The hysteresis step for one disk/kind. A completed failure alerts once per
/// distinct detail; a later pass clears the latch. A non-completed outcome
/// (in progress / unknown / timed out) neither alerts nor clears a real failure
/// latch, so a transient log read cannot mask a known failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfTestStep {
    pub alert: Option<String>,
    pub stored: Option<String>,
}

pub fn selftest_step(outcome: &Outcome, previous: Option<&str>) -> SelfTestStep {
    if outcome.status != "completed" {
        return SelfTestStep {
            alert: None,
            stored: previous.map(str::to_string),
        };
    }
    if outcome.passed {
        return SelfTestStep {
            alert: None,
            stored: None,
        };
    }
    let detail = format!(
        "{} self-test failed: {}",
        outcome.kind,
        if outcome.result.trim().is_empty() {
            "no detail reported"
        } else {
            outcome.result.trim()
        }
    );
    let alert = (previous != Some(detail.as_str())).then(|| detail.clone());
    SelfTestStep {
        alert,
        stored: Some(detail),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn utc(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, min, 0).single().unwrap()
    }

    fn settings() -> SmartSelfTestSettings {
        SmartSelfTestSettings::default()
    }

    #[test]
    fn weekly_occurrence_is_the_most_recent_slot() {
        // 2026-01-05 is a Monday; the default short slot is Sunday 02:00 UTC.
        let now = utc(2026, 1, 5, 10, 0);
        let when = last_weekly_occurrence("Sun 02:00", now).unwrap();
        assert_eq!(when, utc(2026, 1, 4, 2, 0));
        // Before the slot on the scheduled day, it is last week's slot.
        let early = utc(2026, 1, 4, 1, 0);
        let when = last_weekly_occurrence("Sun 02:00", early).unwrap();
        assert_eq!(when, utc(2025, 12, 28, 2, 0));
    }

    #[test]
    fn monthly_occurrence_rolls_back_a_month() {
        let now = utc(2026, 3, 1, 1, 0); // before the 1st 03:00 slot
        let when = last_monthly_occurrence("1 03:00", now).unwrap();
        assert_eq!(when, utc(2026, 2, 1, 3, 0));
        let now = utc(2026, 3, 2, 4, 0);
        let when = last_monthly_occurrence("1 03:00", now).unwrap();
        assert_eq!(when, utc(2026, 3, 1, 3, 0));
    }

    #[test]
    fn parse_rejects_bad_values() {
        assert!(parse_weekly("Funday 02:00").is_err());
        assert!(parse_weekly("Mon 2:00").is_err());
        assert!(parse_monthly("0 03:00").is_err());
        assert!(parse_monthly("32 03:00").is_err());
        assert!(parse_monthly("1 24:00").is_err());
        assert_eq!(parse_weekly("Sun 02:00").unwrap(), (6, 2, 0));
    }

    #[test]
    fn due_runs_once_per_missed_period_not_per_missed_week() {
        let occurrence = utc(2026, 1, 4, 2, 0);
        // Never started: due.
        assert!(is_due(None, Some(occurrence)));
        // Started after the most recent occurrence: not due, even after a long
        // downtime (the next occurrence has not arrived).
        assert!(!is_due(Some(utc(2026, 1, 4, 2, 5)), Some(occurrence)));
        // Started before the most recent occurrence: due exactly once.
        assert!(is_due(Some(utc(2025, 12, 28, 2, 0)), Some(occurrence)));
        assert!(!is_due(Some(utc(2026, 1, 4, 2, 0)), None));
    }

    #[test]
    fn pending_blocks_a_second_start() {
        let pending = PendingTest {
            kind: "short".to_string(),
            started_at: utc(2026, 1, 5, 10, 0),
            start_hours: None,
        };
        let decision = decide_start(
            Some(&pending),
            false,
            false,
            &settings(),
            true,
            true,
            utc(2026, 1, 5, 10, 30),
        );
        assert_eq!(decision, StartDecision::SkipPending);
    }

    #[test]
    fn a_stale_pending_entry_does_not_block_forever() {
        let pending = PendingTest {
            kind: "short".to_string(),
            started_at: utc(2026, 1, 1, 0, 0),
            start_hours: None,
        };
        let decision = decide_start(
            Some(&pending),
            false,
            false,
            &settings(),
            false,
            true,
            utc(2026, 1, 5, 10, 0),
        );
        assert_eq!(decision, StartDecision::Short);
    }

    #[test]
    fn scrub_or_resilver_blocks_a_start() {
        let decision = decide_start(
            None,
            true,
            false,
            &settings(),
            false,
            true,
            utc(2026, 1, 5, 10, 0),
        );
        assert_eq!(decision, StartDecision::SkipScrub);
        // With the guard disabled, the test proceeds.
        let mut s = settings();
        s.skip_during_scrub = false;
        let decision = decide_start(None, true, false, &s, false, true, utc(2026, 1, 5, 10, 0));
        assert_eq!(decision, StartDecision::Short);
    }

    #[test]
    fn standby_is_skipped_by_default() {
        let decision = decide_start(
            None,
            false,
            true,
            &settings(),
            false,
            true,
            utc(2026, 1, 5, 10, 0),
        );
        assert_eq!(decision, StartDecision::SkipStandby);
        let mut s = settings();
        s.skip_standby = false;
        let decision = decide_start(None, false, true, &s, false, true, utc(2026, 1, 5, 10, 0));
        assert_eq!(decision, StartDecision::Short);
    }

    #[test]
    fn long_wins_over_short_when_both_are_due() {
        let decision = decide_start(
            None,
            false,
            false,
            &settings(),
            true,
            true,
            utc(2026, 1, 5, 10, 0),
        );
        assert_eq!(decision, StartDecision::Long);
    }

    #[test]
    fn only_a_scrub_or_resilver_in_progress_blocks() {
        let running = crate::agent::PoolHealth {
            scan_status: Some(PoolScan {
                function: "scrub".to_string(),
                in_progress: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(scrub_or_resilver_running(&[running]));
        let finished = crate::agent::PoolHealth {
            scan_status: Some(PoolScan {
                function: "scrub".to_string(),
                in_progress: false,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(!scrub_or_resilver_running(&[finished]));
        let resilver = crate::agent::PoolHealth {
            scan_status: Some(PoolScan {
                function: "resilver".to_string(),
                in_progress: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(scrub_or_resilver_running(&[resilver]));
    }

    #[test]
    fn a_failed_completed_test_alerts_once_then_clears_on_pass() {
        let failed = Outcome {
            kind: "short".to_string(),
            status: "completed".to_string(),
            passed: false,
            hours: Some(100),
            result: "Completed: read failure".to_string(),
            finished_at: utc(2026, 1, 5, 3, 0),
        };
        let first = selftest_step(&failed, None);
        assert!(first.alert.is_some());
        // Same detail again: latched, no second alert.
        let again = selftest_step(&failed, first.stored.as_deref());
        assert!(again.alert.is_none());
        let passed = Outcome {
            passed: true,
            status: "completed".to_string(),
            result: "Completed without error".to_string(),
            ..failed.clone()
        };
        let cleared = selftest_step(&passed, again.stored.as_deref());
        assert!(cleared.alert.is_none());
        assert!(cleared.stored.is_none());
    }

    #[test]
    fn an_in_progress_or_unknown_outcome_does_not_clear_a_failure_latch() {
        let unknown = Outcome {
            kind: "long".to_string(),
            status: "unknown".to_string(),
            passed: false,
            result: "timed out".to_string(),
            finished_at: utc(2026, 1, 5, 3, 0),
            ..Default::default()
        };
        let step = selftest_step(&unknown, Some("earlier failure"));
        assert!(step.alert.is_none());
        assert_eq!(step.stored.as_deref(), Some("earlier failure"));
    }

    #[test]
    fn a_completed_log_entry_is_read_after_the_start_grace() {
        use crate::agent::{SelfTestEntry, SelfTestLog};
        let pending = PendingTest {
            kind: "short".to_string(),
            started_at: utc(2026, 1, 5, 2, 0),
            start_hours: None,
        };
        let log = SelfTestLog {
            available: true,
            entries: vec![SelfTestEntry {
                kind: "short".to_string(),
                status: "completed".to_string(),
                passed: true,
                hours: Some(42),
                result: "Completed without error".to_string(),
            }],
            ..Default::default()
        };
        let baseline = TestLogBaseline::default();
        // Within the grace window: not read yet.
        assert!(evaluate_pending_with_baseline(
            &pending,
            Some(&baseline),
            &log,
            utc(2026, 1, 5, 2, 1)
        )
        .is_none());
        let outcome =
            evaluate_pending_with_baseline(&pending, Some(&baseline), &log, utc(2026, 1, 5, 2, 10))
                .unwrap();
        assert_eq!(outcome.kind, "short");
        assert!(outcome.passed);
        assert_eq!(outcome.hours, Some(42));
    }

    #[test]
    fn an_aborted_test_finalizes_instead_of_going_stale() {
        use crate::agent::{SelfTestEntry, SelfTestLog};
        let pending = PendingTest {
            kind: "long".to_string(),
            started_at: utc(2026, 1, 5, 2, 0),
            start_hours: Some(100),
        };
        let aborted = SelfTestLog {
            available: true,
            entries: vec![SelfTestEntry {
                kind: "long".to_string(),
                status: "aborted by host".to_string(),
                passed: false,
                hours: Some(101),
                result: "Aborted by host".to_string(),
            }],
            ..Default::default()
        };
        // Shortly after start (well inside the stale window): an aborted test is
        // terminal, so it must finalize now with its status.
        let outcome = evaluate_pending(&pending, &aborted, utc(2026, 1, 5, 3, 0)).unwrap();
        assert_eq!(outcome.status, "aborted by host");
        assert!(!outcome.passed);
        assert_eq!(outcome.hours, Some(101));
    }

    #[test]
    fn running_kind_reads_the_in_progress_entry() {
        use crate::agent::{SelfTestEntry, SelfTestLog};
        let log = SelfTestLog {
            available: true,
            in_progress: true,
            entries: vec![
                SelfTestEntry {
                    kind: "long".to_string(),
                    status: "in progress".to_string(),
                    passed: false,
                    hours: Some(9),
                    result: "50% remaining".to_string(),
                },
                SelfTestEntry {
                    kind: "short".to_string(),
                    status: "completed".to_string(),
                    passed: true,
                    hours: Some(8),
                    result: "Completed without error".to_string(),
                },
            ],
            ..Default::default()
        };
        assert_eq!(running_kind(&log).as_deref(), Some("long"));
        assert_eq!(running_kind(&SelfTestLog::default()), None);
    }

    #[test]
    fn an_in_progress_entry_keeps_the_test_pending_and_is_not_final() {
        use crate::agent::{SelfTestEntry, SelfTestLog};
        let pending = PendingTest {
            kind: "long".to_string(),
            started_at: utc(2026, 1, 5, 2, 0),
            start_hours: Some(100),
        };
        let running = SelfTestLog {
            available: true,
            in_progress: true,
            remaining_percent: Some(40),
            entries: vec![SelfTestEntry {
                kind: "long".to_string(),
                status: "in progress".to_string(),
                passed: false,
                hours: Some(101),
                result: "40% remaining".to_string(),
            }],
            ..Default::default()
        };
        // A mid-run poll must NOT return an outcome (which would clear `pending`
        // and skip the eventual completion).
        assert!(evaluate_pending(&pending, &running, utc(2026, 1, 5, 4, 0)).is_none());

        // Once the entry is terminal, the result is returned even if the poll
        // lands after the MAX window (a long test / agent outage).
        let completed = SelfTestLog {
            available: true,
            in_progress: false,
            entries: vec![SelfTestEntry {
                kind: "long".to_string(),
                status: "completed".to_string(),
                passed: false,
                hours: Some(140),
                result: "Completed: read failure".to_string(),
            }],
            ..Default::default()
        };
        let late = utc(2026, 1, 9, 0, 0); // 4 days later, past LONG_MAX
        let outcome = evaluate_pending(&pending, &completed, late).expect("a late real result");
        assert_eq!(outcome.status, "completed");
        assert!(!outcome.passed);
    }

    #[test]
    fn a_log_entry_older_than_the_start_is_not_this_runs_result() {
        use crate::agent::{SelfTestEntry, SelfTestLog};
        let pending = PendingTest {
            kind: "long".to_string(),
            started_at: utc(2026, 1, 5, 2, 0),
            start_hours: Some(500),
        };
        // A stale completed entry from a previous month (hours far behind the
        // start) must not be read as this run's failure.
        let log = SelfTestLog {
            available: true,
            entries: vec![SelfTestEntry {
                kind: "long".to_string(),
                status: "completed".to_string(),
                passed: false,
                hours: Some(100),
                result: "Completed: read failure".to_string(),
            }],
            ..Default::default()
        };
        assert!(evaluate_pending(&pending, &log, utc(2026, 1, 5, 2, 10)).is_none());
    }

    #[test]
    fn missing_hours_do_not_attribute_an_older_completed_entry() {
        use crate::agent::{SelfTestEntry, SelfTestLog};
        let pending = PendingTest {
            kind: "short".to_string(),
            started_at: utc(2026, 1, 5, 2, 0),
            start_hours: None,
        };
        let old = SelfTestEntry {
            kind: "short".to_string(),
            status: "completed".to_string(),
            passed: false,
            hours: None,
            result: "old failure".to_string(),
        };
        let old_log = SelfTestLog {
            available: true,
            entries: vec![old.clone()],
            ..Default::default()
        };
        let baseline = capture_selftest_baseline(&old_log, "short").expect("available log");
        assert!(
            evaluate_pending_with_baseline(
                &pending,
                Some(&baseline),
                &old_log,
                utc(2026, 1, 5, 2, 10)
            )
            .is_none(),
            "an unchanged pre-existing entry must not be attributed to the new run"
        );
        let fresh = SelfTestEntry {
            kind: "short".to_string(),
            status: "completed".to_string(),
            passed: true,
            hours: None,
            result: "new pass".to_string(),
        };
        let new_log = SelfTestLog {
            available: true,
            entries: vec![fresh, old],
            ..Default::default()
        };
        let outcome = evaluate_pending_with_baseline(
            &pending,
            Some(&baseline),
            &new_log,
            utc(2026, 1, 5, 2, 10),
        )
        .expect("the newly completed entry is this run's result");
        assert!(outcome.passed);
        assert_eq!(outcome.result, "new pass");

        // A legacy pending record with no baseline and no hours fails closed.
        assert!(
            evaluate_pending(&pending, &new_log, utc(2026, 1, 5, 2, 10)).is_none(),
            "without a baseline an unknown-hours entry cannot be proven new"
        );
    }

    #[test]
    fn an_unavailable_self_test_log_never_yields_a_baseline() {
        use crate::agent::{SelfTestEntry, SelfTestLog};
        let log = SelfTestLog {
            available: false,
            entries: vec![SelfTestEntry {
                kind: "short".to_string(),
                status: "completed".to_string(),
                passed: true,
                hours: Some(10),
                result: "ok".to_string(),
            }],
            ..Default::default()
        };
        assert!(capture_selftest_baseline(&log, "short").is_none());
        let baseline = TestLogBaseline::default();
        assert!(!baseline.changed(&log, "short"));
    }

    #[test]
    fn baseline_fingerprint_sequence_detects_cap_shift_and_repeats() {
        use crate::agent::{SelfTestEntry, SelfTestLog};
        fn entry(result: &str) -> SelfTestEntry {
            SelfTestEntry {
                kind: "short".to_string(),
                status: "completed".to_string(),
                passed: true,
                hours: None,
                result: result.to_string(),
            }
        }
        let baseline = capture_selftest_baseline(
            &SelfTestLog {
                available: true,
                entries: vec![entry("a"), entry("a")],
                ..Default::default()
            },
            "short",
        )
        .unwrap();
        // A repeated identical entry still increases the sequence.
        let more = SelfTestLog {
            available: true,
            entries: vec![entry("a"), entry("a"), entry("a")],
            ..Default::default()
        };
        assert!(baseline.changed(&more, "short"));
        // A full 21-entry log whose oldest entry falls off still changes order.
        let mut old_entries: Vec<_> = (0..21).map(|i| entry(&format!("old-{i}"))).collect();
        let capped_baseline = capture_selftest_baseline(
            &SelfTestLog {
                available: true,
                entries: old_entries.clone(),
                ..Default::default()
            },
            "short",
        )
        .unwrap();
        old_entries.pop();
        let capped_new = SelfTestLog {
            available: true,
            entries: std::iter::once(entry("new")).chain(old_entries).collect(),
            ..Default::default()
        };
        assert!(capped_baseline.changed(&capped_new, "short"));
    }

    #[test]
    fn legacy_hours_check_rejects_an_entry_with_unknown_hours() {
        use crate::agent::{SelfTestEntry, SelfTestLog};
        let pending = PendingTest {
            kind: "short".to_string(),
            started_at: utc(2026, 1, 5, 2, 0),
            start_hours: Some(100),
        };
        let log = SelfTestLog {
            available: true,
            entries: vec![SelfTestEntry {
                kind: "short".to_string(),
                status: "completed".to_string(),
                passed: true,
                hours: None,
                result: "unknown-hour".to_string(),
            }],
            ..Default::default()
        };
        assert!(
            evaluate_pending(&pending, &log, utc(2026, 1, 5, 2, 10)).is_none(),
            "an old entry with unknown hours must not be accepted by the legacy check"
        );
    }

    #[test]
    fn identical_full_log_still_completes_after_an_observed_in_progress_phase() {
        use crate::agent::{SelfTestEntry, SelfTestLog};
        let identical = SelfTestEntry {
            kind: "short".to_string(),
            status: "completed".to_string(),
            passed: true,
            hours: None,
            result: "same".to_string(),
        };
        let start_log = SelfTestLog {
            available: true,
            entries: vec![identical.clone(); 21],
            ..Default::default()
        };
        let mut baseline = capture_selftest_baseline(&start_log, "short").expect("available");
        let pending = PendingTest {
            kind: "short".to_string(),
            started_at: utc(2026, 1, 5, 2, 0),
            start_hours: None,
        };
        let mut in_progress = identical.clone();
        in_progress.status = "in progress".to_string();
        let mut running_entries = vec![in_progress; 1];
        running_entries.extend(vec![identical.clone(); 20]);
        let running_log = SelfTestLog {
            available: true,
            in_progress: true,
            entries: running_entries,
            ..Default::default()
        };
        assert!(selftest_observed_in_progress(&running_log, "short"));
        baseline.saw_in_progress = true;
        assert!(
            evaluate_pending_with_baseline(
                &pending,
                Some(&baseline),
                &running_log,
                utc(2026, 1, 5, 2, 10)
            )
            .is_none(),
            "an in-progress run stays pending"
        );
        // The capped completed log is byte-for-byte identical to the start
        // baseline; the observed in-progress transition is the proof.
        assert!(!baseline.changed(&start_log, "short"));
        assert!(!selftest_observed_in_progress(&start_log, "short"));
        let outcome = evaluate_pending_with_baseline(
            &pending,
            Some(&baseline),
            &start_log,
            utc(2026, 1, 5, 2, 10),
        )
        .expect("the newly completed run is attributed via saw_in_progress");
        assert!(outcome.passed);
        // Without the observed transition the identical log stays undecided.
        let mut unobserved = baseline.clone();
        unobserved.saw_in_progress = false;
        assert!(
            evaluate_pending_with_baseline(
                &pending,
                Some(&unobserved),
                &start_log,
                utc(2026, 1, 5, 2, 10)
            )
            .is_none(),
            "neither changed nor observed in progress must fall back to unknown"
        );
    }

    fn identical_log(entries: Vec<crate::agent::SelfTestEntry>) -> serde_json::Value {
        serde_json::json!({
            "available": true,
            "inProgress": false,
            "entries": entries,
        })
    }

    async fn smart_agent_with_logs(
        post_started: bool,
        logs: Vec<serde_json::Value>,
        log_calls: Arc<std::sync::atomic::AtomicUsize>,
        post_calls: Arc<std::sync::atomic::AtomicUsize>,
    ) -> crate::agent::Client {
        use axum::routing::get;
        use axum::{Json, Router};
        let logs = Arc::new(logs);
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
                "/api/v1/pools",
                get(|| async { Json(serde_json::json!([])) }),
            )
            .route(
                "/api/v1/disks/selftest",
                get({
                    let logs = logs.clone();
                    let log_calls = log_calls.clone();
                    move || {
                        let logs = logs.clone();
                        let log_calls = log_calls.clone();
                        async move {
                            let index = log_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            let entry = logs
                                .get(index)
                                .or_else(|| logs.last())
                                .cloned()
                                .unwrap_or_else(|| serde_json::json!({ "available": false }));
                            Json(entry)
                        }
                    }
                })
                .post({
                    let post_calls = post_calls.clone();
                    move || {
                        let post_calls = post_calls.clone();
                        async move {
                            post_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            Json(serde_json::json!({
                                "started": post_started,
                                "message": if post_started { "" } else { "already running" }
                            }))
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        crate::agent::Client::new(&format!("http://{addr}"), "", "").unwrap()
    }

    #[tokio::test]
    async fn post_start_probe_marks_in_progress_so_one_late_tick_finalizes_a_capped_log() {
        use crate::agent::SelfTestEntry;
        let identical = SelfTestEntry {
            kind: "short".to_string(),
            status: "completed".to_string(),
            passed: true,
            hours: Some(100),
            result: "same".to_string(),
        };
        let completed = identical_log(vec![identical.clone(); 21]);
        let mut running = identical.clone();
        running.status = "in progress".to_string();
        running.result = "50% remaining".to_string();
        let mut running_entries = vec![running];
        running_entries.extend(vec![identical.clone(); 20]);
        let running = serde_json::json!({
            "available": true,
            "inProgress": true,
            "entries": running_entries,
        });
        let log_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let post_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let agent = smart_agent_with_logs(
            true,
            vec![completed.clone(), running, completed.clone()],
            log_calls.clone(),
            post_calls.clone(),
        )
        .await;
        let mut state = crate::state::AppState::for_test("test-secret");
        state.agent = Some(Arc::new(agent));
        let now = utc(2026, 1, 4, 2, 5); // Sunday just after the default short slot
        let _ = state.smart_selftests.update("/dev/sdb", |entry| {
            entry.last_long_started = Some(now);
        });

        tick_once(&state, now).await;
        let entry = state.smart_selftests.get("/dev/sdb").expect("state");
        let baseline = entry.pending_baseline.expect("baseline");
        assert!(
            baseline.saw_in_progress,
            "the post-start probe must mark saw_in_progress at start time"
        );
        assert!(entry.pending.is_some());
        assert_eq!(
            log_calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "baseline read plus post-start in-progress probe"
        );
        assert_eq!(post_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // One late tick (15 minutes later) sees only the identical completed
        // log, yet `saw_in_progress` proves the new run finished.
        tick_once(&state, now + chrono::Duration::minutes(15)).await;
        let entry = state.smart_selftests.get("/dev/sdb").expect("state");
        assert!(entry.pending.is_none(), "the completed run must finalize");
        let outcome = entry.last_short.expect("short-test result recorded");
        assert!(outcome.passed);
        assert_eq!(outcome.result, "same");
    }

    #[tokio::test]
    async fn attaching_to_an_already_running_test_marks_saw_in_progress() {
        use crate::agent::SelfTestEntry;
        let old = SelfTestEntry {
            kind: "short".to_string(),
            status: "completed".to_string(),
            passed: true,
            hours: Some(90),
            result: "old".to_string(),
        };
        let running = serde_json::json!({
            "available": true,
            "inProgress": true,
            "entries": [{
                "kind": "short",
                "status": "in progress",
                "passed": false,
                "hours": 100,
                "result": "50% remaining"
            }]
        });
        let log_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let post_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let agent = smart_agent_with_logs(
            false,
            vec![identical_log(vec![old]), running],
            log_calls.clone(),
            post_calls.clone(),
        )
        .await;
        let mut state = crate::state::AppState::for_test("test-secret");
        state.agent = Some(Arc::new(agent));
        let now = utc(2026, 1, 4, 2, 5);
        let _ = state.smart_selftests.update("/dev/sdb", |entry| {
            entry.last_long_started = Some(now);
        });

        tick_once(&state, now).await;
        let entry = state.smart_selftests.get("/dev/sdb").expect("state");
        let pending = entry.pending.expect("running test is attached to");
        assert_eq!(pending.kind, "short");
        let baseline = entry.pending_baseline.expect("baseline");
        assert!(
            baseline.saw_in_progress,
            "attaching to an already-running test must set saw_in_progress"
        );
        assert!(
            baseline.fingerprints[0].starts_with("short|in progress|"),
            "{:?}",
            baseline.fingerprints
        );
    }

    #[tokio::test]
    async fn an_absent_disk_pending_marker_does_not_fast_poll_and_expires_cleanly() {
        use axum::routing::get;
        use axum::{Json, Router};
        let app = Router::new().route(
            "/api/v1/disks/health",
            get(|| async {
                Json(serde_json::json!({
                    "smartctlAvailable": true,
                    "disks": []
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let mut state = crate::state::AppState::for_test("test-secret");
        state.agent = Some(Arc::new(
            crate::agent::Client::new(&format!("http://{addr}"), "", "").unwrap(),
        ));
        let now = utc(2026, 1, 5, 2, 0);
        let _ = state.smart_selftests.put(DiskState {
            device: "/dev/gone".to_string(),
            pending: Some(PendingTest {
                kind: "short".to_string(),
                started_at: now,
                start_hours: Some(10),
            }),
            pending_baseline: Some(TestLogBaseline::default()),
            ..Default::default()
        });

        // A fresh pending marker for a disk no longer reported must not pin
        // the scheduler in 60-second polling, and is kept until its timeout.
        assert!(!tick_once(&state, now + chrono::Duration::minutes(1)).await);
        let entry = state.smart_selftests.get("/dev/gone").expect("state");
        assert!(entry.pending.is_some());
        assert_eq!(
            poll_delay(false, std::time::Duration::from_secs(900)),
            std::time::Duration::from_secs(900),
            "no active present pending means the full 15-minute interval"
        );
        assert_eq!(
            poll_delay(true, std::time::Duration::from_secs(900)),
            std::time::Duration::from_secs(60)
        );

        // Once past its timeout the orphaned marker expires as unknown.
        let after_timeout = now + SHORT_MAX + chrono::Duration::minutes(1);
        assert!(!tick_once(&state, after_timeout).await);
        let entry = state.smart_selftests.get("/dev/gone").expect("state");
        assert!(entry.pending.is_none());
        assert!(entry.pending_baseline.is_none());
        let outcome = entry.last_short.expect("expired outcome recorded");
        assert_eq!(outcome.status, "unknown");
    }

    #[tokio::test]
    async fn transient_health_failure_keeps_fast_poll_until_pending_expires() {
        use axum::routing::get;
        use axum::Router;
        let app = Router::new().route(
            "/api/v1/disks/health",
            get(|| async {
                (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(serde_json::json!({ "error": "agent unavailable" })),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let mut state = crate::state::AppState::for_test("test-secret");
        state.agent = Some(Arc::new(
            crate::agent::Client::new(&format!("http://{addr}"), "", "").unwrap(),
        ));
        let now = utc(2026, 1, 5, 2, 0);
        let _ = state.smart_selftests.put(DiskState {
            device: "/dev/sdb".to_string(),
            pending: Some(PendingTest {
                kind: "short".to_string(),
                started_at: now,
                start_hours: Some(10),
            }),
            pending_baseline: Some(TestLogBaseline::default()),
            ..Default::default()
        });

        // A transient health failure while the test is still within its
        // timeout window keeps the 60-second fast-poll cadence.
        assert!(
            tick_once(&state, now + chrono::Duration::minutes(1)).await,
            "an active pending test must keep fast polling during a health error"
        );
        let entry = state.smart_selftests.get("/dev/sdb").expect("state");
        assert!(entry.pending.is_some());

        // A persistent failure past the timeout expires the marker and drops
        // back to the normal interval.
        let after_timeout = now + SHORT_MAX + chrono::Duration::minutes(1);
        assert!(!tick_once(&state, after_timeout).await);
        let entry = state.smart_selftests.get("/dev/sdb").expect("state");
        assert!(entry.pending.is_none());
        assert!(entry.pending_baseline.is_none());
        let outcome = entry.last_short.expect("expired outcome recorded");
        assert_eq!(outcome.status, "unknown");
        assert!(outcome.result.contains("health report is unavailable"));
    }

    async fn agent_with_statuses(list_status: u16, health_status: u16) -> crate::agent::Client {
        use axum::response::IntoResponse;
        use axum::routing::get;
        let app = axum::Router::new()
            .route(
                "/api/v1/pools",
                get(move || async move {
                    if list_status == 200 {
                        (
                            axum::http::StatusCode::OK,
                            axum::Json(serde_json::json!([{
                                "name": "tank", "size": "1T", "alloc": "0", "free": "1T", "health": "ONLINE"
                            }])),
                        )
                            .into_response()
                    } else {
                        (
                            axum::http::StatusCode::from_u16(list_status).unwrap(),
                            axum::Json(serde_json::json!({ "error": "list failed" })),
                        )
                            .into_response()
                    }
                }),
            )
            .route(
                "/api/v1/pools/{pool}",
                get(move || async move {
                    if health_status == 200 {
                        (
                            axum::http::StatusCode::OK,
                            axum::Json(serde_json::json!({
                                "name": "tank", "state": "ONLINE", "errors": "No known data errors",
                                "scan": "none requested",
                                "scanStatus": {
                                    "function": "none", "state": "completed",
                                    "inProgress": false
                                },
                                "config": []
                            })),
                        )
                            .into_response()
                    } else {
                        (
                            axum::http::StatusCode::from_u16(health_status).unwrap(),
                            axum::Json(serde_json::json!({ "error": "health failed" })),
                        )
                            .into_response()
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        crate::agent::Client::new(&format!("http://{addr}"), "", "").unwrap()
    }

    #[tokio::test]
    async fn scrub_guard_fails_closed_when_pools_cannot_be_listed() {
        let client = agent_with_statuses(500, 200).await;
        assert!(
            scrub_guard_blocks(&client, true).await,
            "a failed pool list must block starts rather than assume no scrub"
        );
        assert!(
            !scrub_guard_blocks(&client, false).await,
            "the guard is disabled when skipDuringScrub is off"
        );
    }

    #[tokio::test]
    async fn scrub_guard_fails_closed_when_pool_health_fails() {
        let client = agent_with_statuses(200, 500).await;
        assert!(
            scrub_guard_blocks(&client, true).await,
            "a failed pool health read must block starts"
        );
        let healthy = agent_with_statuses(200, 200).await;
        assert!(!scrub_guard_blocks(&healthy, true).await);
    }

    #[test]
    fn store_round_trips_and_refuses_a_corrupt_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("smart.json");
        let store = Store::new(path.to_str().unwrap());
        assert!(store.loaded());
        store
            .update("/dev/sda", |entry| {
                entry.last_short_started = Some(utc(2026, 1, 4, 2, 0));
                entry.pending = Some(PendingTest {
                    kind: "short".to_string(),
                    started_at: utc(2026, 1, 4, 2, 0),
                    start_hours: None,
                });
            })
            .unwrap();
        let reloaded = Store::new(path.to_str().unwrap());
        assert_eq!(reloaded.get("/dev/sda").unwrap().device, "/dev/sda");
        assert!(reloaded.get("/dev/sda").unwrap().pending.is_some());

        std::fs::write(&path, b"{not json").unwrap();
        let corrupt = Store::new(path.to_str().unwrap());
        assert!(!corrupt.loaded());
        assert!(corrupt.update("/dev/sdb", |_| {}).is_err());
        let backups = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains("corrupt"))
            .count();
        assert_eq!(backups, 1);
    }
}
