//! Network NUT client, UPS status and the shutdown state machine (FR-UPS).
//!
//! D2: a **network** NUT client only. The API talks to an existing `upsd` on
//! TCP 3493 (chart value `networkPolicy.upsCIDR` opens the egress), polls
//! `LIST VAR`, and drives the shutdown itself. There is no USB handling and no
//! new privileged pod.
//!
//! Everything that decides when to act is pure and clock-injectable
//! ([`Machine`], [`ShutdownSequence`]) so the thresholds, the power-return
//! cancel and the bounded VM stop are unit-tested without a UPS or a node. The
//! poll loop in `main.rs` owns the async I/O and executes the returned
//! [`Action`]s.
//!
//! Shutdown order (FR-UPS-04): gracefully stop VMs through vmd, force-stop any
//! that outlive the bounded graceful window, scale app workloads down, flush
//! the host filesystems (`sync`), then power the node off through Talos. The
//! sequence never runs `zpool export`: Talos owns the pool lifecycle.

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::node_settings::{ShutdownTrigger, UpsSettings};

/// Default `upsd` port.
pub const DEFAULT_PORT: u16 = 3493;

/// How long a connect + `LIST VAR` round trip may take.
pub const NUT_TIMEOUT: Duration = Duration::from_secs(5);

/// A cap on protocol lines, so a hostile or broken server cannot stream
/// forever into memory.
pub const NUT_MAX_LINES: usize = 512;

/// A cap on a single protocol line, so a server that never sends a newline
/// cannot grow one `read_line` buffer without limit.
pub const NUT_MAX_LINE_BYTES: usize = 8 * 1024;

/// A cap on the whole response body, so `NUT_MAX_LINES` giant lines still
/// cannot exhaust memory.
pub const NUT_MAX_BODY_BYTES: usize = 256 * 1024;

/// Wall-clock seconds since the epoch. The single source of `now` for the
/// machine, so tests can pass any value.
pub fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---- NUT protocol -----------------------------------------------------------

/// A parsed NUT `VAR <ups> <name> "<value>"` line.
pub fn parse_var_line(line: &str) -> Option<(String, String)> {
    let line = line.trim();
    let rest = line.strip_prefix("VAR ")?;
    // VAR <ups> <name> "<value>"
    let (_, rest) = rest.split_once(' ')?;
    let (name, value) = rest.split_once(' ')?;
    let value = value.trim();
    let value = value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(value);
    if name.is_empty() {
        return None;
    }
    Some((name.to_string(), value.to_string()))
}

/// Parse a whole `LIST VAR` response body into a variable map. Non-`VAR` lines
/// (`BEGIN LIST VAR`, `END LIST VAR`, an error) are ignored.
pub fn parse_var_list(text: &str) -> HashMap<String, String> {
    text.lines().filter_map(parse_var_line).collect()
}

/// A UPS reading distilled from the NUT variables.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpsReading {
    /// `ups.status`, e.g. `OL`, `OB`, `OB LB`, `OL CHRG`.
    pub status: String,
    /// `battery.charge` as a percentage, when reported.
    pub battery_percent: Option<u8>,
    /// `battery.runtime` in seconds, when reported.
    pub runtime_seconds: Option<u64>,
}

impl UpsReading {
    pub fn from_vars(vars: &HashMap<String, String>) -> Self {
        let status = vars.get("ups.status").cloned().unwrap_or_default();
        // A malformed charge must read as unknown, never 0%: `NaN`/negative
        // would otherwise satisfy any percent floor and start a shutdown on
        // the first on-battery tick. `is_finite() && >= 0.0` rejects both.
        let battery_percent = vars
            .get("battery.charge")
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|v| v.clamp(0.0, 100.0).round() as u8);
        let runtime_seconds = vars
            .get("battery.runtime")
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|v| v.round() as u64);
        Self {
            status,
            battery_percent,
            runtime_seconds,
        }
    }

    fn tokens(&self) -> impl Iterator<Item = &str> {
        self.status.split_whitespace()
    }

    /// Running on battery (`OB` or actively discharging).
    pub fn on_battery(&self) -> bool {
        self.tokens().any(|t| t == "OB" || t == "DISCHRG")
    }

    /// On utility power (`OL`).
    pub fn online(&self) -> bool {
        self.tokens().any(|t| t == "OL")
    }

    /// The UPS reports a low battery (`LB`).
    pub fn low_battery(&self) -> bool {
        self.tokens().any(|t| t == "LB")
    }

    /// A short, secret-free human summary for the dashboard.
    pub fn summary(&self) -> String {
        if self.status.trim().is_empty() {
            return "unknown".to_string();
        }
        match (self.on_battery(), self.low_battery()) {
            (true, true) => "on battery, low".to_string(),
            (true, false) => "on battery".to_string(),
            (false, _) if self.online() => "online".to_string(),
            _ => self.status.trim().to_ascii_lowercase(),
        }
    }
}

/// One NUT target. Credentials are optional; many `upsd` setups expose
/// read-only variables without a login, so `LOGIN` only runs when both are set.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NutTarget {
    pub host: String,
    pub port: u16,
    pub ups_name: String,
    pub username: String,
    pub password: String,
}

impl NutTarget {
    pub fn from_settings(settings: &UpsSettings, username: &str, password: &str) -> Self {
        Self {
            host: settings.host.clone(),
            port: if settings.port == 0 {
                DEFAULT_PORT
            } else {
                settings.port
            },
            ups_name: settings.ups_name.clone(),
            username: username.to_string(),
            password: password.to_string(),
        }
    }
}

/// A NUT client failure. The message never includes a password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NutError(pub String);

impl std::fmt::Display for NutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NutError {}

/// Read `LIST VAR` from the NUT server and distil it into an [`UpsReading`].
///
/// `LOGIN` runs only when both a username and password are supplied. The whole
/// exchange is bounded by `timeout`, by a total byte cap (`take`) and by a
/// per-line cap, and a truncated response without a completed `END LIST VAR` is
/// an error, never a reading.
pub async fn fetch_reading(target: &NutTarget, timeout: Duration) -> Result<UpsReading, NutError> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    type BoundedReader = BufReader<tokio::io::Take<tokio::net::tcp::OwnedReadHalf>>;

    async fn read_bounded_line(reader: &mut BoundedReader) -> Result<(usize, String), NutError> {
        let mut line = String::new();
        let read = reader
            .read_line(&mut line)
            .await
            .map_err(|e| NutError(format!("reading from the UPS server failed: {e}")))?;
        if line.len() > NUT_MAX_LINE_BYTES {
            return Err(NutError("a UPS server response line was too long".into()));
        }
        Ok((read, line))
    }

    if target.host.trim().is_empty() || target.ups_name.trim().is_empty() {
        return Err(NutError("the UPS host and name must be set".into()));
    }
    // The target values are interpolated into the NUT stream, so reject a line
    // break or control character here, at the last layer before the wire.
    if !is_safe_nut_token(&target.ups_name) {
        return Err(NutError(
            "the UPS name contains whitespace or control characters".into(),
        ));
    }
    if !target.username.is_empty() && !is_safe_nut_token(&target.username) {
        return Err(NutError(
            "the UPS username contains whitespace or control characters".into(),
        ));
    }
    if !target.password.is_empty() && !is_safe_nut_secret(&target.password) {
        return Err(NutError(
            "the UPS password contains control characters".into(),
        ));
    }
    let port = if target.port == 0 {
        DEFAULT_PORT
    } else {
        target.port
    };
    let exchange = async {
        let stream = tokio::net::TcpStream::connect((target.host.as_str(), port))
            .await
            .map_err(|e| NutError(format!("connecting to the UPS server failed: {e}")))?;
        let (read_half, mut write_half) = stream.into_split();
        // `take` bounds the whole response (including the LOGIN replies), so
        // a server that never terminates cannot allocate without limit.
        let mut reader = BufReader::new(read_half.take(NUT_MAX_BODY_BYTES as u64));

        if !target.username.is_empty() && !target.password.is_empty() {
            for line in [
                format!("USERNAME {}\n", target.username),
                format!("PASSWORD {}\n", target.password),
            ] {
                write_half
                    .write_all(line.as_bytes())
                    .await
                    .map_err(|e| NutError(format!("writing to the UPS server failed: {e}")))?;
            }
            write_half
                .flush()
                .await
                .map_err(|e| NutError(format!("writing to the UPS server failed: {e}")))?;
            for _ in 0..2 {
                let (_, reply) = read_bounded_line(&mut reader).await?;
                if !reply.trim_start().starts_with("OK") {
                    return Err(NutError("the UPS server rejected the credentials".into()));
                }
            }
        }

        write_half
            .write_all(format!("LIST VAR {}\n", target.ups_name).as_bytes())
            .await
            .map_err(|e| NutError(format!("writing to the UPS server failed: {e}")))?;
        write_half
            .flush()
            .await
            .map_err(|e| NutError(format!("writing to the UPS server failed: {e}")))?;

        let mut body = String::new();
        let mut lines = 0usize;
        let mut completed = false;
        loop {
            let (read, line) = read_bounded_line(&mut reader).await?;
            if read == 0 {
                break;
            }
            lines += 1;
            if lines > NUT_MAX_LINES {
                return Err(NutError("the UPS server response was too long".into()));
            }
            if line.trim_start().starts_with("ERR ") {
                return Err(NutError(format!(
                    "the UPS server refused the request: {}",
                    line.trim()
                )));
            }
            body.push_str(&line);
            if line.trim_start().starts_with("END LIST VAR") {
                completed = true;
                break;
            }
        }
        let _ = write_half.write_all(b"LOGOUT\n").await;
        if !completed {
            return Err(NutError(
                "the UPS server response ended before END LIST VAR".into(),
            ));
        }
        Ok(parse_var_list(&body))
    };

    let vars = tokio::time::timeout(timeout, exchange)
        .await
        .map_err(|_| NutError("the UPS server did not answer in time".into()))??;
    if vars.is_empty() {
        return Err(NutError(
            "the UPS server returned no variables for that UPS name".into(),
        ));
    }
    Ok(UpsReading::from_vars(&vars))
}

/// A NUT token (a UPS name or username) is a single space-free word with no
/// control characters.
fn is_safe_nut_token(value: &str) -> bool {
    !value.is_empty() && !value.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// A NUT secret may contain spaces, but never a line break or control
/// character (which would inject another protocol line).
fn is_safe_nut_secret(value: &str) -> bool {
    !value.chars().any(char::is_control)
}

// ---- Shutdown sequence ------------------------------------------------------

/// The ordered shutdown stages. `Done` is terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownStage {
    /// A bounded graceful ACPI stop through vmd.
    GracefulVms,
    /// Force-stop what survived the graceful window.
    ForceVms,
    /// Scale every installed app workload to zero.
    ScaleDownApps,
    /// Flush host writes before power-off.
    SyncDisks,
    /// Ask Talos to power the node off. This is the shutdown point.
    TalosShutdown,
    Done,
}

/// Why a live shutdown was cancelled, so the notice can say the right thing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelReason {
    /// Utility power returned before the shutdown point.
    PowerRestored,
    /// An admin pressed Cancel (`POST /api/system/ups/cancel`).
    Manual,
    /// The client was disabled or its target cleared.
    Disabled,
}

/// An observable side effect the poll loop performs. Returning actions keeps
/// the timing rules pure and testable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// `on_battery` transition (raised once per outage).
    AlertOnBattery,
    /// `LB` on the UPS (raised once per outage).
    AlertLowBattery,
    /// The policy threshold was reached and the sequence started.
    AlertShutdownInitiated,
    /// The UPS server stopped answering during the policy window.
    AlertCommsLost,
    /// Utility power returned before any shutdown was triggered (ordinary
    /// outage recovery).
    AlertPowerRestored,
    /// A live shutdown sequence was cancelled; the reason selects the text.
    AlertShutdownCancelled(CancelReason),
    /// Undo a partial graceful stop after a cancel.
    CancelShutdown,
    /// Re-enable the app workloads a cancel found scaled down.
    RestoreApps,
    GracefulStopVms,
    ForceStopVms,
    ScaleDownApps,
    SyncDisks,
    ShutdownNode,
}

/// The linear shutdown script with a bounded graceful window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShutdownSequence {
    stage: ShutdownStage,
    /// When the graceful window ends. After this the sequence force-stops.
    deadline: u64,
    graceful_issued: bool,
    /// When the next Talos power-off attempt is due, and how many have run.
    /// A failed attempt is retried with backoff instead of latching.
    next_talos_attempt: u64,
    talos_attempts: u32,
}

impl ShutdownSequence {
    /// Start at `now`, allowing `timeout_secs` for the graceful VM stop.
    pub fn start(timeout_secs: u64, now: u64) -> Self {
        Self {
            stage: ShutdownStage::GracefulVms,
            deadline: now.saturating_add(timeout_secs),
            graceful_issued: false,
            next_talos_attempt: 0,
            talos_attempts: 0,
        }
    }

    pub fn stage(&self) -> ShutdownStage {
        self.stage
    }

    /// Whether the app workload scale-down has run, so a restore is needed.
    pub fn apps_scaled(&self) -> bool {
        !matches!(
            self.stage,
            ShutdownStage::GracefulVms | ShutdownStage::ForceVms
        )
    }

    /// Whether utility power returning now can still abort the sequence. Every
    /// stage before the node has actually powered off is cancellable, because a
    /// cancel now restores exactly what the sequence changed (VMs it stopped,
    /// app workloads it scaled with their prior replica counts).
    pub fn cancellable(&self) -> bool {
        self.stage != ShutdownStage::Done
    }

    /// The backoff before the next Talos power-off attempt: 10 s, doubling, up
    /// to 60 s. No attempt happens after a successful power-off (the node is
    /// gone), so the retry only matters for an API/Talos error.
    fn talos_backoff(attempts: u32) -> u64 {
        // attempts is the count already made (>= 1): the first retry waits 10 s,
        // then 20, 40, capped at 60.
        let shift = attempts.saturating_sub(1).min(3);
        (10u64 << shift).min(60)
    }

    /// The next action, or `None` while the graceful window is still open and
    /// VMs are alive. `vms_running` is the live count the loop observed.
    pub fn poll(&mut self, now: u64, vms_running: u32) -> Option<Action> {
        match self.stage {
            ShutdownStage::GracefulVms => {
                if !self.graceful_issued {
                    self.graceful_issued = true;
                    return Some(Action::GracefulStopVms);
                }
                if now >= self.deadline {
                    self.stage = ShutdownStage::ForceVms;
                    return Some(Action::ForceStopVms);
                }
                if vms_running == 0 {
                    self.stage = ShutdownStage::ScaleDownApps;
                    return Some(Action::ScaleDownApps);
                }
                None
            }
            ShutdownStage::ForceVms => {
                self.stage = ShutdownStage::ScaleDownApps;
                Some(Action::ScaleDownApps)
            }
            ShutdownStage::ScaleDownApps => {
                self.stage = ShutdownStage::SyncDisks;
                Some(Action::SyncDisks)
            }
            ShutdownStage::SyncDisks => {
                self.stage = ShutdownStage::TalosShutdown;
                // Issue the first attempt now and arm the backoff for a retry
                // if it fails.
                self.talos_attempts = 1;
                self.next_talos_attempt =
                    now.saturating_add(Self::talos_backoff(self.talos_attempts));
                Some(Action::ShutdownNode)
            }
            ShutdownStage::TalosShutdown => {
                if now < self.next_talos_attempt {
                    return None;
                }
                self.talos_attempts = self.talos_attempts.saturating_add(1);
                self.next_talos_attempt =
                    now.saturating_add(Self::talos_backoff(self.talos_attempts));
                Some(Action::ShutdownNode)
            }
            ShutdownStage::Done => None,
        }
    }
}

/// Coarse phase exposed to the dashboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Disabled,
    Online,
    OnBattery,
    ShuttingDown,
}

impl Phase {
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::Disabled => "disabled",
            Phase::Online => "online",
            Phase::OnBattery => "on-battery",
            Phase::ShuttingDown => "shutting-down",
        }
    }
}

/// The pure UPS policy/supervisor. Feed it the latest reading (or `None` when
/// the server is unreachable) and the live VM count; it returns the actions to
/// perform. `now` is injected so every timing rule is deterministic in tests.
#[derive(Debug, Clone)]
pub struct Machine {
    settings: UpsSettings,
    phase: Phase,
    /// When the current outage began.
    on_battery_since: u64,
    on_battery_alerted: bool,
    low_battery_alerted: bool,
    comms_lost_alerted: bool,
    /// Set by an explicit abort: the policy stays disarmed until the UPS
    /// reports a positive `OL`, so a misfire cancel is not immediately redone.
    trigger_suppressed: bool,
    /// A cancel the machine detected itself (a power return mid-sequence).
    /// The runtime consumes it and runs the single abort/restore path, so
    /// every abort — detected or requested — shares one implementation.
    pending_abort: Option<CancelReason>,
    sequence: Option<ShutdownSequence>,
}

impl Machine {
    pub fn new(settings: UpsSettings) -> Self {
        let phase = if settings.poll_ready() {
            Phase::Online
        } else {
            Phase::Disabled
        };
        Self {
            settings,
            phase,
            on_battery_since: 0,
            on_battery_alerted: false,
            low_battery_alerted: false,
            comms_lost_alerted: false,
            trigger_suppressed: false,
            pending_abort: None,
            sequence: None,
        }
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn sequence(&self) -> Option<&ShutdownSequence> {
        self.sequence.as_ref()
    }

    /// Apply a changed UPS section without discarding live state. Thresholds
    /// and the target are replaced, but an in-progress sequence keeps its
    /// stage/deadline and the phase/latches are preserved: a settings save (or
    /// an unrelated Buddy save) must never restart a running shutdown or the
    /// on-battery countdown. Disabling the client explicitly does stop it.
    pub fn apply_settings(&mut self, settings: UpsSettings) -> Option<CancelReason> {
        if self.settings == settings {
            return None;
        }
        let was_ready = self.settings.poll_ready();
        self.settings = settings;
        if !self.settings.poll_ready() {
            // Disabling (or clearing the target) is an explicit stop. The
            // runtime runs the single abort/restore path for this reason.
            self.phase = Phase::Disabled;
            return Some(CancelReason::Disabled);
        }
        if !was_ready && self.sequence.is_none() {
            self.phase = Phase::Online;
        }
        // A policy change does NOT re-arm the trigger: the UPS is still on
        // battery, so re-enabling here would re-trigger within one poll and
        // undo the operator's cancel. Only a positive `OL` re-arms (see
        // `tick`), matching FR-UPS-04.
        None
    }

    fn clear_outage_latches(&mut self) {
        self.on_battery_alerted = false;
        self.low_battery_alerted = false;
        self.comms_lost_alerted = false;
        self.on_battery_since = 0;
    }

    /// Evaluate one poll. `vms_running` is the live count; only zero vs
    /// nonzero matters.
    pub fn tick(
        &mut self,
        reading: Option<&UpsReading>,
        vms_running: u32,
        now: u64,
    ) -> Vec<Action> {
        // A sequence already in progress always finishes, even if the client
        // was disabled or its target cleared after the trigger.
        if !self.settings.poll_ready() && self.sequence.is_none() {
            self.phase = Phase::Disabled;
            self.clear_outage_latches();
            return Vec::new();
        }
        let mut actions = Vec::new();

        if let Some(mut sequence) = self.sequence.take() {
            if sequence.cancellable() {
                if let Some(reading) = reading {
                    // Only a positive "online" cancels: `OL` present and `OB`
                    // absent. An empty/partial status, `LB`, `ALARM` or `CHRG`
                    // says nothing about utility power and must not restart the
                    // VMs mid-shutdown.
                    if reading.online() && !reading.on_battery() {
                        // Power came back mid-sequence. Hand off to the runtime's
                        // single abort path (which owns the restore + notice),
                        // keeping the sequence so it can report what it scaled.
                        self.sequence = Some(sequence);
                        self.pending_abort = Some(CancelReason::PowerRestored);
                        return Vec::new();
                    }
                }
            }
            if let Some(action) = sequence.poll(now, vms_running) {
                if action == Action::ShutdownNode {
                    self.phase = Phase::ShuttingDown;
                }
                actions.push(action);
            }
            if reading.is_none() && !self.comms_lost_alerted {
                self.comms_lost_alerted = true;
                actions.push(Action::AlertCommsLost);
            }
            self.sequence = Some(sequence);
            return actions;
        }

        let Some(reading) = reading else {
            if !self.comms_lost_alerted {
                self.comms_lost_alerted = true;
                actions.push(Action::AlertCommsLost);
            }
            return actions;
        };
        self.comms_lost_alerted = false;

        if !reading.on_battery() {
            // A positive `OL` is "online"; anything ambiguous (empty status,
            // `ALARM`, `CHRG`) leaves the phase untouched rather than claiming
            // power was restored.
            if reading.online() {
                if self.phase == Phase::OnBattery {
                    // No shutdown was triggered here, so this is a plain
                    // recovery, never a cancellation notice.
                    actions.push(Action::AlertPowerRestored);
                }
                self.phase = Phase::Online;
                self.clear_outage_latches();
                // A positive `OL` re-arms the policy after an abort.
                self.trigger_suppressed = false;
            }
            return actions;
        }

        // On battery.
        if self.phase != Phase::OnBattery {
            self.phase = Phase::OnBattery;
            self.on_battery_since = now;
        }
        if !self.on_battery_alerted {
            self.on_battery_alerted = true;
            actions.push(Action::AlertOnBattery);
        }
        if reading.low_battery() && !self.low_battery_alerted {
            self.low_battery_alerted = true;
            actions.push(Action::AlertLowBattery);
        }
        if !self.trigger_suppressed && self.trigger_reached(reading, now) {
            self.phase = Phase::ShuttingDown;
            actions.push(Action::AlertShutdownInitiated);
            self.sequence = Some(ShutdownSequence::start(
                self.settings.graceful_vm_timeout_seconds,
                now,
            ));
            // Emit the first stage action in the same tick.
            if let Some(mut sequence) = self.sequence.take() {
                if let Some(action) = sequence.poll(now, vms_running) {
                    actions.push(action);
                }
                self.sequence = Some(sequence);
            }
        }
        actions
    }

    /// Stop any live sequence and report whether it had scaled apps down. The
    /// caller (the runtime's single abort path) builds the actions, so every
    /// abort reason shares one implementation.
    ///
    /// The trigger is latched off until the UPS reports a positive `OL` again
    /// for a Manual or Disabled abort: a cancel must not be undone one poll
    /// later while the battery is still below the threshold. A PowerRestored
    /// abort is re-armed immediately: the `OL` reading that caused it is the
    /// re-arm condition, so a renewed outage must still shut the node down.
    pub fn abort(&mut self, reason: CancelReason) -> bool {
        let scaled = self
            .sequence
            .take()
            .map(|sequence| sequence.apps_scaled())
            .unwrap_or(false);
        self.pending_abort = None;
        self.phase = if self.settings.poll_ready() {
            Phase::Online
        } else {
            Phase::Disabled
        };
        self.trigger_suppressed = !matches!(reason, CancelReason::PowerRestored);
        self.clear_outage_latches();
        scaled
    }

    /// Take a cancel the machine detected itself (a power return).
    pub fn take_pending_abort(&mut self) -> Option<CancelReason> {
        self.pending_abort.take()
    }

    /// Whether a shutdown is in progress.
    pub fn shutting_down(&self) -> bool {
        self.sequence.is_some()
    }

    /// Disarm the trigger until a positive `OL` (used when a cancel restores a
    /// persisted record from a previous process, which has no live sequence).
    pub fn suppress_trigger(&mut self) {
        self.trigger_suppressed = true;
    }

    /// Whether the configured policy condition is met.
    fn trigger_reached(&self, reading: &UpsReading, now: u64) -> bool {
        match self.settings.shutdown_trigger {
            ShutdownTrigger::BatteryPercent => reading
                .battery_percent
                .map(|percent| percent <= self.settings.battery_percent)
                .unwrap_or(false),
            ShutdownTrigger::SecondsOnBattery => {
                now.saturating_sub(self.on_battery_since) >= self.settings.on_battery_seconds
            }
        }
    }
}

/// The status the dashboard and settings page read. Secret-free by
/// construction: it carries no host, port or credential.
#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpsStatus {
    pub enabled: bool,
    pub configured: bool,
    pub connected: bool,
    pub ups_name: String,
    pub status: String,
    pub battery_percent: Option<u8>,
    pub runtime_seconds: Option<u64>,
    pub on_battery: bool,
    pub low_battery: bool,
    pub phase: String,
    /// Whether a shutdown sequence is in progress (drives the Cancel button).
    pub shutting_down: bool,
    pub last_error: String,
    pub updated_at: u64,
}

impl UpsStatus {
    pub fn view(&self) -> serde_json::Value {
        serde_json::json!({
            "enabled": self.enabled,
            "configured": self.configured,
            "connected": self.connected,
            "upsName": self.ups_name,
            "status": self.status,
            "batteryPercent": self.battery_percent,
            "runtimeSeconds": self.runtime_seconds,
            "onBattery": self.on_battery,
            "lowBattery": self.low_battery,
            "phase": self.phase,
            "shuttingDown": self.shutting_down,
            "lastError": self.last_error,
            "updatedAt": self.updated_at,
        })
    }
}

/// The on-disk record of an in-progress shutdown, so a restart mid-outage can
/// still restore exactly what the sequence changed (FR-UPS-04).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ShutdownRecord {
    /// Stage name at the last write (`graceful-vms`, `force-vms`,
    /// `scale-down-apps`, `sync-disks`, `talos-shutdown`).
    #[serde(default)]
    pub stage: String,
    /// VMs the sequence stopped.
    #[serde(default)]
    pub stopped_vms: Vec<String>,
    /// App workloads the sequence scaled down, with the prior replica counts.
    #[serde(default)]
    pub scaled_apps: Vec<ScaledWorkload>,
}

/// The shared UPS state: the current machine plus the last status snapshot.
pub struct Runtime {
    machine: std::sync::Mutex<Machine>,
    status: std::sync::Mutex<UpsStatus>,
    /// Where the [`ShutdownRecord`] is persisted. Empty disables persistence
    /// (tests, and a state with no writable data dir).
    record_path: String,
    /// The UPS section the machine was built for. Keyed to the section, not the
    /// document-wide generation, so a Buddy save never rebuilds it.
    last_settings: std::sync::Mutex<UpsSettings>,
    /// VMs this shutdown stopped, so a cancel can restore exactly those.
    stopped_vms: std::sync::Mutex<Vec<String>>,
    /// App workloads this shutdown scaled down, with their prior replica
    /// counts, so a cancel restores exactly those. Keyed `namespace/kind/name`
    /// (kept in a stable order for determinism).
    scaled_apps: std::sync::Mutex<Vec<ScaledWorkload>>,
    /// Counts actually restored by the current cancel, so the notice reflects
    /// what really happened rather than claiming a restore that was a no-op.
    restored_vms: std::sync::atomic::AtomicU32,
    restored_apps: std::sync::atomic::AtomicU32,
}

/// One app workload the shutdown scaled down, with the replica count to
/// restore on cancel.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ScaledWorkload {
    pub namespace: String,
    pub kind: String,
    pub name: String,
    pub replicas: u32,
}

impl Runtime {
    pub fn new(settings: UpsSettings) -> Self {
        Self::new_with_record_path(settings, "")
    }

    /// Build a runtime that persists its in-progress shutdown record to
    /// `record_path`, so a restart mid-outage can still restore workloads.
    pub fn new_with_record_path(settings: UpsSettings, record_path: &str) -> Self {
        let status = UpsStatus {
            enabled: settings.enabled,
            configured: settings.poll_ready(),
            ups_name: settings.ups_name.clone(),
            phase: if settings.poll_ready() {
                Phase::Online.as_str().to_string()
            } else {
                Phase::Disabled.as_str().to_string()
            },
            ..Default::default()
        };
        let runtime = Self {
            machine: std::sync::Mutex::new(Machine::new(settings.clone())),
            status: std::sync::Mutex::new(status),
            record_path: record_path.to_string(),
            last_settings: std::sync::Mutex::new(settings.clone()),
            stopped_vms: std::sync::Mutex::new(Vec::new()),
            scaled_apps: std::sync::Mutex::new(Vec::new()),
            restored_vms: std::sync::atomic::AtomicU32::new(0),
            restored_apps: std::sync::atomic::AtomicU32::new(0),
        };
        // Seed the restore lists from a record a previous process left behind
        // (a restart mid-outage), so a cancel can still restore the workloads.
        let record = runtime.load_record();
        if !record.stopped_vms.is_empty() || !record.scaled_apps.is_empty() {
            *runtime.stopped_vms.lock().unwrap() = record.stopped_vms;
            *runtime.scaled_apps.lock().unwrap() = record.scaled_apps;
            runtime.status.lock().unwrap().shutting_down = true;
        }
        runtime
    }

    /// Whether a shutdown (or a persisted restore record from a previous
    /// process) is still outstanding, so the Cancel affordance stays available.
    fn has_pending_restore(&self) -> bool {
        !self.stopped_vms.lock().unwrap().is_empty() || !self.scaled_apps.lock().unwrap().is_empty()
    }

    /// Load a persisted shutdown record (a restart mid-outage), so a cancel
    /// after the restart still restores the right VMs and replica counts.
    pub fn load_record(&self) -> ShutdownRecord {
        if self.record_path.is_empty() {
            return ShutdownRecord::default();
        }
        let Ok(data) = std::fs::read(&self.record_path) else {
            return ShutdownRecord::default();
        };
        serde_json::from_slice(&data).unwrap_or_default()
    }

    /// Persist the current record. Called whenever the sequence stops VMs or
    /// scales apps, so a crash cannot lose what to restore.
    pub fn persist_record(&self, stage: &str) {
        if self.record_path.is_empty() {
            return;
        }
        let record = ShutdownRecord {
            stage: stage.to_string(),
            stopped_vms: self.stopped_vms.lock().unwrap().clone(),
            scaled_apps: self.scaled_apps.lock().unwrap().clone(),
        };
        let data = match serde_json::to_vec_pretty(&record) {
            Ok(data) => data,
            Err(e) => {
                tracing::warn!("could not marshal the UPS shutdown record: {e}");
                return;
            }
        };
        if let Err(e) = crate::chartsrepo::write_atomic(&self.record_path, &data, 0o600, 0o750) {
            tracing::warn!("could not persist the UPS shutdown record: {e}");
        }
    }

    pub fn note_restored_vms(&self, count: u32) {
        self.restored_vms
            .store(count, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn note_restored_apps(&self, count: u32) {
        self.restored_apps
            .store(count, std::sync::atomic::Ordering::SeqCst);
    }

    /// The counts restored by the cancel path, reset for next time.
    pub fn take_restore_summary(&self) -> (u32, u32) {
        (
            self.restored_vms
                .swap(0, std::sync::atomic::Ordering::SeqCst),
            self.restored_apps
                .swap(0, std::sync::atomic::Ordering::SeqCst),
        )
    }

    /// Delete the persisted record only once nothing is left to restore. A
    /// failed restore leaves the record so it can be retried.
    pub fn clear_record_if_restored(&self) {
        if !self.has_pending_restore() {
            self.clear_record();
        }
    }

    /// Clear the persisted record after a cancel or a completed shutdown.
    pub fn clear_record(&self) {
        if self.record_path.is_empty() {
            return;
        }
        if let Err(e) = std::fs::remove_file(&self.record_path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("could not remove the UPS shutdown record: {e}");
            }
        }
    }

    /// Reconfigure the machine when the UPS section changed. The comparison is
    /// on the section value, not the document-wide settings generation, so an
    /// unrelated (e.g. Buddy) save is a no-op and never disturbs a shutdown.
    /// Returns any restore actions a disable triggered.
    pub fn sync_settings(&self, settings: UpsSettings) -> Vec<Action> {
        {
            let mut last = self.last_settings.lock().unwrap();
            if *last == settings {
                return Vec::new();
            }
            *last = settings.clone();
        }
        let reason = {
            let mut machine = self.machine.lock().unwrap();
            let reason = machine.apply_settings(settings.clone());
            let mut status = self.status.lock().unwrap();
            status.enabled = settings.enabled;
            status.configured = settings.poll_ready();
            status.ups_name = settings.ups_name.clone();
            status.phase = machine.phase().as_str().to_string();
            // A persisted restore record from a previous process keeps this true.
            status.shutting_down = machine.shutting_down() || self.has_pending_restore();
            reason
        };
        // Disabling runs the same single abort/restore path as an admin Cancel.
        match reason {
            Some(reason) => self.abort_and_restore(reason),
            None => Vec::new(),
        }
    }

    /// Abort a live shutdown from the admin Cancel action. Delegates to the
    /// single `abort_and_restore` path so it shares every other reason's logic.
    pub fn cancel(&self) -> Vec<Action> {
        self.abort_and_restore(CancelReason::Manual)
    }

    /// The single abort/restore path every cancel routes through, whatever its
    /// reason: an admin Cancel, the client being disabled, or utility power
    /// returning. It stops any live sequence, queues VM restarts and
    /// `RestoreApps` whenever a live sequence scaled something or a persisted
    /// record is outstanding, disarms the trigger until `OL`, and emits the
    /// reason-specific notice. Returns empty when nothing was in progress.
    pub fn abort_and_restore(&self, reason: CancelReason) -> Vec<Action> {
        let mut machine = self.machine.lock().unwrap();
        let machine_active = machine.shutting_down();
        let record_pending = self.has_pending_restore();
        if !machine_active && !record_pending {
            // Nothing to abort: never emit a false cancellation notice.
            return Vec::new();
        }
        let scaled = machine.abort(reason);
        let mut actions = Vec::new();
        if scaled || record_pending {
            actions.push(Action::RestoreApps);
        }
        actions.push(Action::CancelShutdown);
        actions.push(Action::AlertShutdownCancelled(reason));

        let mut status = self.status.lock().unwrap();
        status.phase = machine.phase().as_str().to_string();
        // Still shutting down while a record remains; the cancel runs restore
        // first and only then clears the record.
        status.shutting_down = machine.shutting_down() || self.has_pending_restore();
        actions
    }

    /// Recompute the status flag after a restore completes, so the dashboard
    /// and the cancel route agree without waiting for the next poll.
    pub fn refresh_shutting_down(&self) {
        let active = self.shutting_down();
        self.status.lock().unwrap().shutting_down = active;
    }

    /// Whether a shutdown is in progress, for the Cancel button and status.
    /// True while the machine has a live sequence or a restore record is
    /// outstanding (so a restart mid-outage can still be cancelled).
    pub fn shutting_down(&self) -> bool {
        self.machine.lock().unwrap().shutting_down() || self.has_pending_restore()
    }

    pub fn tick(&self, reading: Option<&UpsReading>, vms_running: u32, now: u64) -> Vec<Action> {
        let (mut actions, pending_abort) = {
            let mut machine = self.machine.lock().unwrap();
            let actions = machine.tick(reading, vms_running, now);
            (actions, machine.take_pending_abort())
        };
        // A power return mid-sequence is handled by the one abort path, so it
        // restores VMs and a persisted record exactly like a manual cancel.
        if let Some(reason) = pending_abort {
            actions.extend(self.abort_and_restore(reason));
        }
        let machine = self.machine.lock().unwrap();
        let phase = machine.phase().as_str().to_string();
        // Must agree with `Runtime::shutting_down()`: a live sequence or an
        // outstanding persisted restore record both count, so the Cancel
        // affordance does not vanish after the first tick post-restart.
        let shutting_down = machine.shutting_down() || {
            !self.stopped_vms.lock().unwrap().is_empty()
                || !self.scaled_apps.lock().unwrap().is_empty()
        };
        let mut status = self.status.lock().unwrap();
        status.phase = phase;
        status.shutting_down = shutting_down;
        if let Some(reading) = reading {
            status.connected = true;
            status.status = reading.summary();
            status.battery_percent = reading.battery_percent;
            status.runtime_seconds = reading.runtime_seconds;
            status.on_battery = reading.on_battery();
            status.low_battery = reading.low_battery();
            status.last_error.clear();
        } else {
            status.connected = false;
        }
        status.updated_at = now;
        actions
    }

    /// Refresh the status from a one-off read (the Test button) without
    /// touching the policy machine: a manual probe must never start a shutdown.
    pub fn record_reading(&self, reading: &UpsReading) {
        let mut status = self.status.lock().unwrap();
        status.connected = true;
        status.status = reading.summary();
        status.battery_percent = reading.battery_percent;
        status.runtime_seconds = reading.runtime_seconds;
        status.on_battery = reading.on_battery();
        status.low_battery = reading.low_battery();
        status.last_error.clear();
        status.updated_at = now_epoch();
    }

    pub fn record_error(&self, message: &str) {
        let mut status = self.status.lock().unwrap();
        status.connected = false;
        status.last_error = message.to_string();
        status.updated_at = now_epoch();
    }

    pub fn status(&self) -> UpsStatus {
        self.status.lock().unwrap().clone()
    }

    pub fn remember_stopped_vms(&self, names: Vec<String>) {
        *self.stopped_vms.lock().unwrap() = names;
    }

    pub fn take_stopped_vms(&self) -> Vec<String> {
        std::mem::take(&mut *self.stopped_vms.lock().unwrap())
    }

    pub fn remember_scaled_apps(&self, workloads: Vec<ScaledWorkload>) {
        *self.scaled_apps.lock().unwrap() = workloads;
    }

    /// Merge freshly-scaled workloads into the record without ever overwriting
    /// a previously-recorded prior count or recording a zero. After a restart
    /// mid-outage the apps are already at zero, so the new read yields no
    /// positive counts and the earlier record must survive.
    pub fn merge_scaled_apps(&self, workloads: Vec<ScaledWorkload>) {
        let mut current = self.scaled_apps.lock().unwrap();
        for workload in workloads {
            if workload.replicas == 0 {
                continue;
            }
            match current.iter_mut().find(|existing| {
                existing.namespace == workload.namespace
                    && existing.kind == workload.kind
                    && existing.name == workload.name
            }) {
                Some(existing) => {
                    // Keep the original prior count; never lower it to a later
                    // (already-scaled-down) read.
                    if existing.replicas == 0 {
                        existing.replicas = workload.replicas;
                    }
                }
                None => current.push(workload),
            }
        }
    }

    pub fn take_scaled_apps(&self) -> Vec<ScaledWorkload> {
        std::mem::take(&mut *self.scaled_apps.lock().unwrap())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(status: &str, percent: Option<u8>) -> UpsReading {
        UpsReading {
            status: status.to_string(),
            battery_percent: percent,
            runtime_seconds: Some(600),
        }
    }

    fn settings(trigger: ShutdownTrigger) -> UpsSettings {
        UpsSettings {
            enabled: true,
            host: "ups.example".into(),
            port: 3493,
            ups_name: "nas".into(),
            credentials_set: false,
            shutdown_trigger: trigger,
            battery_percent: 20,
            on_battery_seconds: 300,
            graceful_vm_timeout_seconds: 120,
        }
    }

    #[test]
    fn parses_var_lines_and_quoted_values() {
        assert_eq!(
            parse_var_line(r#"VAR nas battery.charge "100""#),
            Some(("battery.charge".to_string(), "100".to_string()))
        );
        assert_eq!(
            parse_var_line(r#"VAR nas ups.model "Smart UPS 1500""#),
            Some(("ups.model".to_string(), "Smart UPS 1500".to_string()))
        );
        assert_eq!(parse_var_line("BEGIN LIST VAR nas"), None);
        assert_eq!(parse_var_line("END LIST VAR nas"), None);
        assert_eq!(parse_var_line("ERR ACCESS-DENIED"), None);
    }

    #[test]
    fn parses_a_whole_list_var_body() {
        let body = "BEGIN LIST VAR nas\n\
                    VAR nas battery.charge \"87\"\n\
                    VAR nas battery.runtime \"1830\"\n\
                    VAR nas ups.status \"OB LB\"\n\
                    END LIST VAR nas\n";
        let vars = parse_var_list(body);
        assert_eq!(vars.get("battery.charge").map(String::as_str), Some("87"));
        let reading = UpsReading::from_vars(&vars);
        assert_eq!(reading.battery_percent, Some(87));
        assert_eq!(reading.runtime_seconds, Some(1830));
        assert!(reading.on_battery());
        assert!(reading.low_battery());
        assert!(!reading.online());
    }

    #[test]
    fn status_tokens_are_parsed_independently_of_order() {
        assert!(reading("OL CHRG", None).online());
        assert!(!reading("OL CHRG", None).on_battery());
        assert!(reading("OB DISCHRG", None).on_battery());
        assert!(reading("OB LB", None).low_battery());
        assert!(!reading("OL", None).low_battery());
        assert_eq!(reading("OL", None).summary(), "online");
        assert_eq!(reading("OB", None).summary(), "on battery");
        assert_eq!(reading("OB LB", None).summary(), "on battery, low");
    }

    #[test]
    fn battery_percent_threshold_triggers_once_and_alerts_with_hysteresis() {
        let mut machine = Machine::new(settings(ShutdownTrigger::BatteryPercent));
        // First on-battery tick: alert, no shutdown yet (charge is fine).
        let actions = machine.tick(Some(&reading("OB", Some(80))), 0, 10);
        assert_eq!(actions, vec![Action::AlertOnBattery]);
        // Still on battery: no repeat alert.
        assert!(machine
            .tick(Some(&reading("OB", Some(60))), 0, 20)
            .is_empty());
        // Crossing the floor starts the sequence and emits the graceful stop.
        let actions = machine.tick(Some(&reading("OB", Some(20))), 2, 30);
        assert_eq!(
            actions,
            vec![Action::AlertShutdownInitiated, Action::GracefulStopVms]
        );
        assert_eq!(machine.phase(), Phase::ShuttingDown);
    }

    #[test]
    fn seconds_on_battery_trigger_uses_elapsed_time() {
        let mut machine = Machine::new(settings(ShutdownTrigger::SecondsOnBattery));
        machine.tick(Some(&reading("OB", Some(90))), 0, 1_000);
        // 299 s elapsed: still waiting.
        assert!(machine
            .tick(Some(&reading("OB", Some(90))), 0, 1_299)
            .is_empty());
        // 300 s elapsed: trigger.
        let actions = machine.tick(Some(&reading("OB", Some(90))), 0, 1_300);
        assert!(actions.contains(&Action::AlertShutdownInitiated));
        assert!(actions.contains(&Action::GracefulStopVms));
    }

    #[test]
    fn power_return_requests_a_cancel_before_the_shutdown_point() {
        let mut machine = Machine::new(settings(ShutdownTrigger::BatteryPercent));
        machine.tick(Some(&reading("OB", Some(15))), 1, 10);
        // Utility power returns during the graceful window: the machine records
        // a pending abort for the runtime's single abort path.
        let actions = machine.tick(Some(&reading("OL", Some(40))), 1, 20);
        assert!(actions.is_empty(), "{actions:?}");
        assert_eq!(
            machine.take_pending_abort(),
            Some(CancelReason::PowerRestored)
        );
        assert!(machine.sequence().is_some(), "kept for the abort path");
    }

    #[test]
    fn a_cancel_clears_the_outage_latches_so_a_new_outage_alerts_again() {
        let mut machine = Machine::new(settings(ShutdownTrigger::BatteryPercent));
        assert_eq!(
            machine.tick(Some(&reading("OB", Some(90))), 0, 10),
            vec![Action::AlertOnBattery]
        );
        // Power back and forth: the next outage alerts again.
        machine.tick(Some(&reading("OL", Some(100))), 0, 20);
        assert_eq!(
            machine.tick(Some(&reading("OB", Some(90))), 0, 30),
            vec![Action::AlertOnBattery]
        );
    }

    #[test]
    fn bounded_graceful_stop_then_force_then_shutdown() {
        let mut machine = Machine::new(settings(ShutdownTrigger::BatteryPercent));
        // Trigger at t=0; timeout is 120 s.
        let actions = machine.tick(Some(&reading("OB", Some(10))), 1, 0);
        assert!(actions.contains(&Action::GracefulStopVms));
        // Still running inside the window: nothing new.
        assert!(machine
            .tick(Some(&reading("OB", Some(9))), 1, 60)
            .is_empty());
        // Past the deadline: force-stop, then scale down, sync, shut down.
        let force = machine.tick(Some(&reading("OB", Some(8))), 1, 120);
        assert_eq!(force, vec![Action::ForceStopVms]);
        let scale = machine.tick(Some(&reading("OB", Some(7))), 1, 121);
        assert_eq!(scale, vec![Action::ScaleDownApps]);
        let sync = machine.tick(Some(&reading("OB", Some(6))), 0, 122);
        assert_eq!(sync, vec![Action::SyncDisks]);
        let shutdown = machine.tick(Some(&reading("OB", Some(5))), 0, 123);
        assert_eq!(shutdown, vec![Action::ShutdownNode]);
        // A failed power-off is not terminal: it retries after the backoff.
        let between = machine.tick(Some(&reading("OB", Some(4))), 0, 124);
        assert!(between.is_empty(), "unexpected {between:?}");
        let retry = machine.tick(Some(&reading("OB", Some(3))), 0, 134);
        assert_eq!(retry, vec![Action::ShutdownNode]);
    }

    #[test]
    fn a_failed_talos_power_off_retries_and_stays_cancellable() {
        let mut machine = Machine::new(settings(ShutdownTrigger::BatteryPercent));
        machine.tick(Some(&reading("OB", Some(10))), 0, 0);
        machine.tick(Some(&reading("OB", Some(9))), 0, 1);
        machine.tick(Some(&reading("OB", Some(9))), 0, 2);
        assert_eq!(
            machine.tick(Some(&reading("OB", Some(9))), 0, 3),
            vec![Action::ShutdownNode]
        );
        // Power returns during the retry window: the machine defers the cancel
        // to the runtime's abort path, and stays cancellable.
        let actions = machine.tick(Some(&reading("OL", Some(50))), 0, 4);
        assert!(actions.is_empty(), "{actions:?}");
        assert_eq!(
            machine.take_pending_abort(),
            Some(CancelReason::PowerRestored)
        );
    }

    #[test]
    fn all_vms_stopping_early_skips_the_force_stop() {
        let mut machine = Machine::new(settings(ShutdownTrigger::BatteryPercent));
        machine.tick(Some(&reading("OB", Some(10))), 2, 0);
        // The graceful stop finished well inside the window.
        let actions = machine.tick(Some(&reading("OB", Some(9))), 0, 30);
        assert_eq!(actions, vec![Action::ScaleDownApps]);
    }

    #[test]
    fn comms_lost_alerts_once_per_outage() {
        let mut machine = Machine::new(settings(ShutdownTrigger::BatteryPercent));
        assert_eq!(machine.tick(None, 0, 10), vec![Action::AlertCommsLost]);
        assert!(machine.tick(None, 0, 20).is_empty());
        // A successful read clears the latch.
        machine.tick(Some(&reading("OL", Some(100))), 0, 30);
        assert_eq!(machine.tick(None, 0, 40), vec![Action::AlertCommsLost]);
    }

    #[test]
    fn a_cancel_after_the_app_scale_down_restores_the_apps() {
        let mut machine = Machine::new(settings(ShutdownTrigger::BatteryPercent));
        machine.tick(Some(&reading("OB", Some(10))), 0, 0);
        // VMs already gone: the sequence moves to the scale-down stage.
        assert_eq!(
            machine.tick(Some(&reading("OB", Some(9))), 0, 10),
            vec![Action::ScaleDownApps]
        );
        // Power returns after app scaling: the cancel reports that apps were
        // scaled, so the runtime restores them.
        machine.tick(Some(&reading("OL", Some(50))), 0, 20);
        assert_eq!(
            machine.take_pending_abort(),
            Some(CancelReason::PowerRestored)
        );
        assert!(
            machine.abort(CancelReason::PowerRestored),
            "the sequence had scaled apps"
        );
    }

    #[test]
    fn an_ambiguous_status_does_not_cancel_a_shutdown() {
        // Empty, LB, ALARM and CHRG say nothing about utility power; only a
        // positive OL cancels. These must not restart the VMs mid-shutdown.
        for status in ["", "LB", "ALARM", "CHRG", "OB LB"] {
            let mut machine = Machine::new(settings(ShutdownTrigger::BatteryPercent));
            machine.tick(Some(&reading("OB", Some(10))), 1, 0);
            let actions = machine.tick(Some(&reading(status, Some(50))), 1, 10);
            assert!(
                !actions.contains(&Action::CancelShutdown),
                "status {status:?} must not cancel: {actions:?}"
            );
        }
    }

    #[test]
    fn a_malformed_charge_reads_as_unknown_not_zero() {
        // NaN/negative/non-numeric must not satisfy the percent floor.
        for raw in ["NaN", "-5", "not-a-number", ""] {
            let mut vars = HashMap::new();
            vars.insert("ups.status".to_string(), "OB".to_string());
            vars.insert("battery.charge".to_string(), raw.to_string());
            let reading = UpsReading::from_vars(&vars);
            assert_eq!(reading.battery_percent, None, "charge {raw:?}");
        }
        // A real value still parses and clamps.
        let mut vars = HashMap::new();
        vars.insert("battery.charge".to_string(), "108.4".to_string());
        assert_eq!(UpsReading::from_vars(&vars).battery_percent, Some(100));
    }

    #[test]
    fn an_unrelated_settings_save_does_not_reset_a_shutdown() {
        let runtime = Runtime::new(settings(ShutdownTrigger::BatteryPercent));
        runtime.tick(Some(&reading("OB", Some(10))), 2, 0);
        // The sequence is now in the graceful stage.
        assert!(runtime.machine.lock().unwrap().sequence().is_some());
        // A Buddy save bumps the document generation but not the UPS section;
        // `sync_settings` sees the same section and must be a no-op.
        runtime.sync_settings(settings(ShutdownTrigger::BatteryPercent));
        let machine = runtime.machine.lock().unwrap();
        assert!(
            machine.sequence().is_some(),
            "an unchanged UPS section must not reset a live sequence"
        );
        assert_eq!(machine.phase(), Phase::ShuttingDown);
    }

    #[test]
    fn a_changed_threshold_keeps_the_live_sequence_and_latches() {
        let runtime = Runtime::new(settings(ShutdownTrigger::SecondsOnBattery));
        runtime.tick(Some(&reading("OB", Some(60))), 1, 0);
        // New thresholds arrive mid-outage.
        let mut changed = settings(ShutdownTrigger::SecondsOnBattery);
        changed.on_battery_seconds = 45;
        runtime.sync_settings(changed);
        let machine = runtime.machine.lock().unwrap();
        // The outage start is preserved, so the countdown is not restarted...
        assert_eq!(machine.on_battery_since, 0);
        // ...and the on-battery alert latch is kept (no duplicate alert).
        assert!(machine.on_battery_alerted);
        assert_eq!(machine.phase(), Phase::OnBattery);
    }

    #[test]
    fn an_explicit_abort_reports_whether_scale_down_ran() {
        // During the VM stages nothing was scaled.
        let mut machine = Machine::new(settings(ShutdownTrigger::BatteryPercent));
        machine.tick(Some(&reading("OB", Some(10))), 1, 0);
        assert!(
            !machine.abort(CancelReason::Manual),
            "no scale-down ran yet"
        );
        assert!(machine.sequence().is_none());

        // After ScaleDownApps ran, abort reports it.
        let mut machine = Machine::new(settings(ShutdownTrigger::BatteryPercent));
        machine.tick(Some(&reading("OB", Some(10))), 0, 0);
        machine.tick(Some(&reading("OB", Some(9))), 0, 1); // -> ScaleDownApps
        assert!(machine.abort(CancelReason::Manual), "scale-down ran");
    }

    #[test]
    fn a_talos_stage_cancel_is_still_possible() {
        let mut machine = Machine::new(settings(ShutdownTrigger::BatteryPercent));
        machine.tick(Some(&reading("OB", Some(10))), 0, 0);
        machine.tick(Some(&reading("OB", Some(9))), 0, 1); // ScaleDownApps
        machine.tick(Some(&reading("OB", Some(9))), 0, 2); // SyncDisks
        assert_eq!(
            machine.tick(Some(&reading("OB", Some(9))), 0, 3),
            vec![Action::ShutdownNode]
        );
        // Power returns during the Talos retry window: the machine records a
        // pending abort for the runtime's single abort path.
        let actions = machine.tick(Some(&reading("OL", Some(50))), 0, 4);
        assert!(actions.is_empty(), "{actions:?}");
        assert_eq!(
            machine.take_pending_abort(),
            Some(CancelReason::PowerRestored)
        );
    }

    #[test]
    fn disabling_the_client_returns_the_disabled_reason() {
        let mut machine = Machine::new(settings(ShutdownTrigger::BatteryPercent));
        machine.tick(Some(&reading("OB", Some(10))), 1, 0);
        let mut disabled = settings(ShutdownTrigger::BatteryPercent);
        disabled.enabled = false;
        // The machine reports the reason; the runtime runs the abort/restore.
        assert_eq!(
            machine.apply_settings(disabled),
            Some(CancelReason::Disabled)
        );
        assert_eq!(machine.phase(), Phase::Disabled);
    }

    /// Serve one canned reply then close, for the protocol tests.
    async fn one_shot_server(reply: &'static str) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
                let (read, mut write) = stream.split();
                let mut reader = BufReader::new(read);
                let mut line = String::new();
                // Read the LIST VAR command, then answer.
                let _ = reader.read_line(&mut line).await;
                let _ = write.write_all(reply.as_bytes()).await;
                let _ = write.flush().await;
            }
        });
        port
    }

    #[tokio::test]
    async fn a_truncated_list_var_is_an_error_not_a_reading() {
        let port = one_shot_server("BEGIN LIST VAR nas\nVAR nas ups.status \"OB\"\n").await;
        let target = NutTarget {
            host: "127.0.0.1".into(),
            port,
            ups_name: "nas".into(),
            username: String::new(),
            password: String::new(),
        };
        let error = fetch_reading(&target, Duration::from_secs(2))
            .await
            .expect_err("a response without END LIST VAR must fail");
        assert!(error.0.contains("END LIST VAR"), "{error}");
    }

    #[tokio::test]
    async fn a_complete_list_var_is_a_reading() {
        let port = one_shot_server(
            "BEGIN LIST VAR nas\nVAR nas ups.status \"OL\"\nVAR nas battery.charge \"90\"\nEND LIST VAR nas\n",
        )
        .await;
        let target = NutTarget {
            host: "127.0.0.1".into(),
            port,
            ups_name: "nas".into(),
            username: String::new(),
            password: String::new(),
        };
        let reading = fetch_reading(&target, Duration::from_secs(2))
            .await
            .unwrap();
        assert!(reading.online());
        assert_eq!(reading.battery_percent, Some(90));
    }

    #[tokio::test]
    async fn unsafe_target_tokens_are_refused_before_the_wire() {
        let target = NutTarget {
            host: "127.0.0.1".into(),
            port: 1,
            ups_name: "nas\nLOGOUT".into(),
            username: String::new(),
            password: String::new(),
        };
        let error = fetch_reading(&target, Duration::from_millis(50))
            .await
            .expect_err("a line break in the name must be refused");
        assert!(error.0.contains("control"), "{error}");
    }

    #[test]
    fn a_policy_change_while_on_battery_keeps_the_suppression() {
        let runtime = Runtime::new(settings(ShutdownTrigger::BatteryPercent));
        runtime.tick(Some(&reading("OB", Some(10))), 0, 0);
        runtime.cancel();
        // A settings save that only lowers the floor must not re-arm the
        // policy while the UPS is still on battery: that would undo the cancel.
        let mut changed = settings(ShutdownTrigger::BatteryPercent);
        changed.battery_percent = 50;
        runtime.sync_settings(changed);
        let next = runtime.tick(Some(&reading("OB", Some(10))), 0, 15);
        assert!(
            !next.contains(&Action::AlertShutdownInitiated),
            "a policy change must not re-trigger below the new floor: {next:?}"
        );
        // Only a positive `OL` re-arms it.
        runtime.tick(Some(&reading("OL", Some(90))), 0, 30);
        let retrigger = runtime.tick(Some(&reading("OB", Some(10))), 0, 45);
        assert!(
            retrigger.contains(&Action::AlertShutdownInitiated),
            "{retrigger:?}"
        );
    }

    #[test]
    fn a_manual_cancel_suppresses_the_trigger_until_power_returns() {
        let mut machine = Machine::new(settings(ShutdownTrigger::BatteryPercent));
        machine.tick(Some(&reading("OB", Some(10))), 0, 0);
        assert!(machine.sequence().is_some());
        assert!(!machine.abort(CancelReason::Manual));
        assert!(machine.take_pending_abort().is_none());
        // Still on battery below the floor: the next poll must NOT restart the
        // shutdown, or a cancel would buy a single poll.
        let next = machine.tick(Some(&reading("OB", Some(10))), 0, 15);
        assert!(!next.contains(&Action::AlertShutdownInitiated), "{next:?}");
        assert!(machine.sequence().is_none());
        // Utility power returns: the policy re-arms...
        machine.tick(Some(&reading("OL", Some(60))), 0, 30);
        // ...so a fresh outage below the floor triggers again.
        let retrigger = machine.tick(Some(&reading("OB", Some(10))), 0, 45);
        assert!(
            retrigger.contains(&Action::AlertShutdownInitiated),
            "{retrigger:?}"
        );
    }

    #[test]
    fn a_merge_never_overwrites_a_recorded_prior_count_with_zero() {
        let runtime = Runtime::new(settings(ShutdownTrigger::BatteryPercent));
        runtime.remember_scaled_apps(vec![ScaledWorkload {
            namespace: "ns".into(),
            kind: "deployment".into(),
            name: "photos".into(),
            replicas: 3,
        }]);
        // A restart re-run reads zero (already scaled) and must not erase 3.
        runtime.merge_scaled_apps(vec![ScaledWorkload {
            namespace: "ns".into(),
            kind: "deployment".into(),
            name: "photos".into(),
            replicas: 0,
        }]);
        // A brand-new workload is added.
        runtime.merge_scaled_apps(vec![ScaledWorkload {
            namespace: "ns".into(),
            kind: "statefulset".into(),
            name: "db".into(),
            replicas: 2,
        }]);
        let apps = runtime.take_scaled_apps();
        assert_eq!(apps.len(), 2);
        let photos = apps.iter().find(|a| a.name == "photos").unwrap();
        assert_eq!(photos.replicas, 3, "the prior count must survive");
        assert_eq!(apps.iter().find(|a| a.name == "db").unwrap().replicas, 2);
    }

    #[test]
    fn shutting_down_stays_visible_after_a_tick_with_a_persisted_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ups-shutdown.json");
        let runtime = Runtime::new_with_record_path(
            settings(ShutdownTrigger::BatteryPercent),
            path.to_str().unwrap(),
        );
        runtime.remember_stopped_vms(vec!["vm-a".into()]);
        runtime.persist_record("graceful-vms");
        let restarted = Runtime::new_with_record_path(
            settings(ShutdownTrigger::BatteryPercent),
            path.to_str().unwrap(),
        );
        // The first tick must not hide an outstanding restore record.
        restarted.tick(Some(&reading("OL", Some(90))), 0, 10);
        assert!(restarted.shutting_down());
        assert!(restarted.status().shutting_down);
    }

    #[test]
    fn a_cancel_during_graceful_vms_still_restores_a_persisted_record() {
        // After a restart mid-outage the fresh machine starts at GracefulVms;
        // a cancel there would queue no RestoreApps on its own, but the record
        // holds apps the previous process scaled. It must still restore them.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ups-shutdown.json");
        let previous = Runtime::new_with_record_path(
            settings(ShutdownTrigger::BatteryPercent),
            path.to_str().unwrap(),
        );
        previous.remember_stopped_vms(vec!["vm-a".into()]);
        previous.remember_scaled_apps(vec![ScaledWorkload {
            namespace: "ns".into(),
            kind: "deployment".into(),
            name: "photos".into(),
            replicas: 4,
        }]);
        previous.persist_record("graceful-vms");

        let restarted = Runtime::new_with_record_path(
            settings(ShutdownTrigger::BatteryPercent),
            path.to_str().unwrap(),
        );
        // Drive the machine into a live GracefulVms sequence (as a fresh
        // outage would) so `abort()` alone would not request a restore.
        restarted.tick(Some(&reading("OB", Some(10))), 1, 0);
        assert!(restarted.machine.lock().unwrap().shutting_down());
        let actions = restarted.cancel();
        assert!(
            actions.contains(&Action::RestoreApps),
            "a cancel must restore the persisted record: {actions:?}"
        );
        // The recorded prior count survives for the restore to use.
        assert_eq!(restarted.take_scaled_apps()[0].replicas, 4);
        // The trigger is disarmed after a cancel for a persisted record.
        let next = restarted.tick(Some(&reading("OB", Some(10))), 0, 15);
        assert!(!next.contains(&Action::AlertShutdownInitiated), "{next:?}");
    }

    #[test]
    fn a_power_return_with_a_persisted_record_restores_and_clears_after() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ups-shutdown.json");
        let previous = Runtime::new_with_record_path(
            settings(ShutdownTrigger::BatteryPercent),
            path.to_str().unwrap(),
        );
        previous.remember_scaled_apps(vec![ScaledWorkload {
            namespace: "ns".into(),
            kind: "deployment".into(),
            name: "photos".into(),
            replicas: 2,
        }]);
        previous.persist_record("graceful-vms");

        let restarted = Runtime::new_with_record_path(
            settings(ShutdownTrigger::BatteryPercent),
            path.to_str().unwrap(),
        );
        restarted.tick(Some(&reading("OB", Some(10))), 1, 0);
        // Power returns during the live GracefulVms sequence; the pending
        // record must be restored even though the machine cancel alone would
        // not request it.
        let actions = restarted.tick(Some(&reading("OL", Some(80))), 1, 10);
        assert!(actions.contains(&Action::RestoreApps), "{actions:?}");
        // The record is not cleared until the restore actually consumes it.
        assert!(restarted.has_pending_restore());
        assert_eq!(restarted.take_scaled_apps().len(), 1);
        assert!(!restarted.has_pending_restore());
        restarted.clear_record_if_restored();
        assert!(restarted.load_record() == ShutdownRecord::default());
    }

    /// Every abort reason across every starting state must go through the one
    /// path and behave identically: restore when there is work to undo, disarm
    /// the trigger, and emit exactly one reason-specific notice.
    #[test]
    fn every_abort_reason_routes_through_one_restore_path() {
        let reasons = [
            CancelReason::Manual,
            CancelReason::PowerRestored,
            CancelReason::Disabled,
        ];
        // A live sequence at each stage, plus record-only and nothing-pending.
        #[derive(Clone, Copy, Debug)]
        enum Start {
            Graceful,
            Force,
            Scaled,
            Talos,
            RecordOnly,
            Empty,
        }
        for reason in reasons {
            for start in [
                Start::Graceful,
                Start::Force,
                Start::Scaled,
                Start::Talos,
                Start::RecordOnly,
                Start::Empty,
            ] {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("ups-shutdown.json");
                let runtime = Runtime::new_with_record_path(
                    settings(ShutdownTrigger::BatteryPercent),
                    path.to_str().unwrap(),
                );
                let scaled_in_machine = match start {
                    Start::Graceful => {
                        runtime.tick(Some(&reading("OB", Some(10))), 2, 0);
                        false
                    }
                    Start::Force => {
                        runtime.tick(Some(&reading("OB", Some(10))), 2, 0);
                        runtime.tick(Some(&reading("OB", Some(9))), 2, 120);
                        false
                    }
                    Start::Scaled => {
                        runtime.tick(Some(&reading("OB", Some(10))), 0, 0);
                        runtime.tick(Some(&reading("OB", Some(9))), 0, 10);
                        true
                    }
                    Start::Talos => {
                        runtime.tick(Some(&reading("OB", Some(10))), 0, 0);
                        runtime.tick(Some(&reading("OB", Some(9))), 0, 10);
                        runtime.tick(Some(&reading("OB", Some(9))), 0, 20);
                        runtime.tick(Some(&reading("OB", Some(9))), 0, 30);
                        true
                    }
                    Start::RecordOnly => false,
                    Start::Empty => false,
                };
                if matches!(start, Start::RecordOnly) {
                    runtime.remember_scaled_apps(vec![ScaledWorkload {
                        namespace: "ns".into(),
                        kind: "deployment".into(),
                        name: "photos".into(),
                        replicas: 3,
                    }]);
                    runtime.persist_record("scale-down-apps");
                }
                let pending = !matches!(start, Start::Empty);
                let actions = runtime.abort_and_restore(reason);
                if !pending {
                    assert!(
                        actions.is_empty(),
                        "empty start must not notice: {actions:?}"
                    );
                    continue;
                }
                assert!(
                    actions.contains(&Action::CancelShutdown),
                    "{reason:?}/{start:?}: {actions:?}"
                );
                assert!(
                    actions
                        .iter()
                        .filter(|a| matches!(a, Action::AlertShutdownCancelled(_)))
                        .count()
                        == 1,
                    "exactly one notice: {actions:?}"
                );
                // A live sequence past the VM stages, or any record-only case,
                // restores apps; a graceful/force stage with no record does not.
                let expects_restore = scaled_in_machine || matches!(start, Start::RecordOnly);
                assert_eq!(
                    actions.contains(&Action::RestoreApps),
                    expects_restore,
                    "{reason:?}/{start:?}: {actions:?}"
                );
                // Suppression applies only to Manual and Disabled aborts.
                // PowerRestored is re-armed immediately: the `OL` that caused
                // it satisfies the re-arm, so a renewed outage must still act.
                let expects_suppressed = !matches!(reason, CancelReason::PowerRestored);
                let next = runtime.tick(Some(&reading("OB", Some(5))), 0, 200);
                assert_eq!(
                    !next.contains(&Action::AlertShutdownInitiated),
                    expects_suppressed,
                    "{reason:?}/{start:?}: suppression mismatch: {next:?}"
                );
            }
        }
    }

    #[test]
    fn shutting_down_clears_in_the_same_tick_as_a_successful_restore() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ups-shutdown.json");
        let runtime = Runtime::new_with_record_path(
            settings(ShutdownTrigger::BatteryPercent),
            path.to_str().unwrap(),
        );
        runtime.remember_scaled_apps(vec![ScaledWorkload {
            namespace: "ns".into(),
            kind: "deployment".into(),
            name: "photos".into(),
            replicas: 2,
        }]);
        runtime.persist_record("scale-down-apps");
        // A fresh process (or the next tick) sees the outstanding record.
        let runtime = Runtime::new_with_record_path(
            settings(ShutdownTrigger::BatteryPercent),
            path.to_str().unwrap(),
        );
        assert!(runtime.status().shutting_down);

        // Simulate the restore action consuming the record, then the notice
        // refreshing the flag (as the execute path does) in the same tick.
        runtime.take_scaled_apps();
        runtime.clear_record_if_restored();
        runtime.refresh_shutting_down();
        assert!(
            !runtime.status().shutting_down,
            "a completed restore must clear the flag without waiting a poll"
        );
        assert!(!runtime.shutting_down());
    }

    #[test]
    fn a_partial_restore_persists_only_the_failed_workloads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ups-shutdown.json");
        let runtime = Runtime::new_with_record_path(
            settings(ShutdownTrigger::BatteryPercent),
            path.to_str().unwrap(),
        );
        // Two apps scaled; one restore succeeds, one fails, so the record is
        // rewritten to the failed workload only.
        runtime.remember_scaled_apps(vec![
            ScaledWorkload {
                namespace: "ns".into(),
                kind: "deployment".into(),
                name: "photos".into(),
                replicas: 3,
            },
            ScaledWorkload {
                namespace: "ns".into(),
                kind: "statefulset".into(),
                name: "db".into(),
                replicas: 2,
            },
        ]);
        // Simulate a successful restore of photos and a failed restore of db:
        // the code consumes both, then merges the failure back.
        let all = runtime.take_scaled_apps();
        let failed: Vec<_> = all.into_iter().filter(|w| w.name == "db").collect();
        runtime.merge_scaled_apps(failed);
        runtime.persist_record("partial-restore");

        // A restart sees only db, so it neither re-seeds photos nor reports the
        // shutdown as still pending beyond db.
        let restarted = Runtime::new_with_record_path(
            settings(ShutdownTrigger::BatteryPercent),
            path.to_str().unwrap(),
        );
        let record = restarted.load_record();
        assert_eq!(record.scaled_apps.len(), 1);
        assert_eq!(record.scaled_apps[0].name, "db");
        assert_eq!(record.scaled_apps[0].replicas, 2);

        // Once that last workload is restored, the file is deleted.
        restarted.take_scaled_apps();
        restarted.clear_record_if_restored();
        assert!(restarted.load_record() == ShutdownRecord::default());
        assert!(!restarted.shutting_down());
    }

    #[test]
    fn a_momentary_restore_does_not_disable_future_shutdowns() {
        // OB below threshold -> sequence -> OL (abort + restore) -> OB below
        // threshold again must start a second sequence. A power-return abort
        // must not leave the trigger suppressed.
        let mut machine = Machine::new(settings(ShutdownTrigger::BatteryPercent));
        machine.tick(Some(&reading("OB", Some(10))), 0, 0);
        assert!(machine.sequence().is_some());
        assert_eq!(
            machine
                .tick(Some(&reading("OL", Some(80))), 0, 10)
                .into_iter()
                .collect::<Vec<_>>(),
            Vec::new()
        );
        assert_eq!(
            machine.take_pending_abort(),
            Some(CancelReason::PowerRestored)
        );
        machine.abort(CancelReason::PowerRestored);
        // A second outage below the floor must shut down again.
        let re = machine.tick(Some(&reading("OB", Some(10))), 0, 20);
        assert!(
            re.contains(&Action::AlertShutdownInitiated),
            "a renewed outage must still trigger: {re:?}"
        );
    }

    #[test]
    fn a_shutdown_record_survives_a_restart_and_can_be_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ups-shutdown.json");
        let runtime = Runtime::new_with_record_path(
            settings(ShutdownTrigger::BatteryPercent),
            path.to_str().unwrap(),
        );
        runtime.remember_stopped_vms(vec!["vm-a".into()]);
        runtime.remember_scaled_apps(vec![ScaledWorkload {
            namespace: "naslos-app-1".into(),
            kind: "deployment".into(),
            name: "photos".into(),
            replicas: 3,
        }]);
        runtime.persist_record("scale-down-apps");

        // A fresh process (a restart mid-outage) loads the record and offers a
        // cancel that restores exactly the recorded workloads.
        let restarted = Runtime::new_with_record_path(
            settings(ShutdownTrigger::BatteryPercent),
            path.to_str().unwrap(),
        );
        assert!(
            restarted.shutting_down(),
            "the outstanding record must be visible"
        );
        let record = restarted.load_record();
        assert_eq!(record.stopped_vms, vec!["vm-a".to_string()]);
        assert_eq!(record.scaled_apps[0].replicas, 3);
        let actions = restarted.cancel();
        assert!(actions.contains(&Action::RestoreApps), "{actions:?}");
        assert_eq!(restarted.take_scaled_apps()[0].replicas, 3);
        assert_eq!(restarted.take_stopped_vms(), vec!["vm-a".to_string()]);
    }

    #[test]
    fn a_disabled_policy_never_acts() {
        let mut machine = Machine::new(UpsSettings::default());
        assert!(machine
            .tick(Some(&reading("OB", Some(1))), 3, 100)
            .is_empty());
        assert_eq!(machine.phase(), Phase::Disabled);
    }

    #[test]
    fn battery_status_is_not_used_when_unreported() {
        let mut machine = Machine::new(settings(ShutdownTrigger::BatteryPercent));
        machine.tick(Some(&reading("OB", None)), 0, 0);
        // No reported charge means no percent trigger, but the seconds trigger
        // is not active either, so the sequence never starts here.
        assert_eq!(machine.phase(), Phase::OnBattery);
    }
}
