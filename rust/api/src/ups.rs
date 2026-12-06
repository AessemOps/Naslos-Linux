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
        let battery_percent = vars
            .get("battery.charge")
            .and_then(|v| v.trim().parse::<f64>().ok())
            .map(|v| v.clamp(0.0, 100.0).round() as u8);
        let runtime_seconds = vars
            .get("battery.runtime")
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| *v >= 0.0)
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
/// exchange is bounded by `timeout`, and the line count is capped so a rogue
/// server cannot exhaust memory.
pub async fn fetch_reading(target: &NutTarget, timeout: Duration) -> Result<UpsReading, NutError> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    if target.host.trim().is_empty() || target.ups_name.trim().is_empty() {
        return Err(NutError("the UPS host and name must be set".into()));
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
        let mut reader = BufReader::new(read_half);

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
                let mut reply = String::new();
                reader
                    .read_line(&mut reply)
                    .await
                    .map_err(|e| NutError(format!("reading from the UPS server failed: {e}")))?;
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
        loop {
            let mut line = String::new();
            let read = reader
                .read_line(&mut line)
                .await
                .map_err(|e| NutError(format!("reading from the UPS server failed: {e}")))?;
            if read == 0 {
                break;
            }
            lines += 1;
            if lines > NUT_MAX_LINES {
                return Err(NutError("the UPS server response was too long".into()));
            }
            body.push_str(&line);
            if line.trim_start().starts_with("END LIST VAR") {
                break;
            }
            if line.trim_start().starts_with("ERR ") {
                return Err(NutError(format!(
                    "the UPS server refused the request: {}",
                    line.trim()
                )));
            }
        }
        let _ = write_half.write_all(b"LOGOUT\n").await;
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
    /// Utility power returned before the shutdown point; the sequence aborted.
    AlertPowerRestored,
    /// Undo a partial graceful stop after a cancel.
    CancelShutdown,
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
}

impl ShutdownSequence {
    /// Start at `now`, allowing `timeout_secs` for the graceful VM stop.
    pub fn start(timeout_secs: u64, now: u64) -> Self {
        Self {
            stage: ShutdownStage::GracefulVms,
            deadline: now.saturating_add(timeout_secs),
            graceful_issued: false,
        }
    }

    pub fn stage(&self) -> ShutdownStage {
        self.stage
    }

    /// Whether utility power returning now can still abort the sequence. Once
    /// app workloads are scaled down the node completes the power-off; a fresh
    /// boot restores them.
    pub fn cancellable(&self) -> bool {
        matches!(
            self.stage,
            ShutdownStage::GracefulVms | ShutdownStage::ForceVms
        )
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
                Some(Action::ShutdownNode)
            }
            ShutdownStage::TalosShutdown | ShutdownStage::Done => None,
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
            sequence: None,
        }
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn sequence(&self) -> Option<&ShutdownSequence> {
        self.sequence.as_ref()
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
        if !self.settings.poll_ready() {
            self.phase = Phase::Disabled;
            self.sequence = None;
            self.clear_outage_latches();
            return Vec::new();
        }
        let mut actions = Vec::new();

        if let Some(mut sequence) = self.sequence.take() {
            if sequence.cancellable() {
                if let Some(reading) = reading {
                    if !reading.on_battery() {
                        self.phase = Phase::Online;
                        self.clear_outage_latches();
                        actions.push(Action::CancelShutdown);
                        actions.push(Action::AlertPowerRestored);
                        return actions;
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
            if self.phase == Phase::OnBattery {
                actions.push(Action::AlertPowerRestored);
            }
            self.phase = Phase::Online;
            self.clear_outage_latches();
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
        if self.trigger_reached(reading, now) {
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
            "lastError": self.last_error,
            "updatedAt": self.updated_at,
        })
    }
}

/// The shared UPS state: the current machine plus the last status snapshot.
pub struct Runtime {
    machine: std::sync::Mutex<Machine>,
    status: std::sync::Mutex<UpsStatus>,
    /// The settings generation the machine was built for.
    generation: std::sync::atomic::AtomicU64,
    /// VMs this shutdown stopped, so a cancel can restore them.
    stopped_vms: std::sync::Mutex<Vec<String>>,
}

impl Runtime {
    pub fn new(settings: UpsSettings) -> Self {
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
        Self {
            machine: std::sync::Mutex::new(Machine::new(settings)),
            status: std::sync::Mutex::new(status),
            generation: std::sync::atomic::AtomicU64::new(0),
            stopped_vms: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// Rebuild the machine when the settings generation changed. The caller
    /// passes the current settings; an unchanged generation is a no-op.
    pub fn sync_settings(&self, settings: UpsSettings, generation: u64) {
        if self.generation.load(std::sync::atomic::Ordering::SeqCst) == generation {
            return;
        }
        let mut machine = self.machine.lock().unwrap();
        *machine = Machine::new(settings.clone());
        self.generation
            .store(generation, std::sync::atomic::Ordering::SeqCst);
        let mut status = self.status.lock().unwrap();
        status.enabled = settings.enabled;
        status.configured = settings.poll_ready();
        status.ups_name = settings.ups_name.clone();
        status.phase = machine.phase().as_str().to_string();
    }

    pub fn tick(&self, reading: Option<&UpsReading>, vms_running: u32, now: u64) -> Vec<Action> {
        let mut machine = self.machine.lock().unwrap();
        let actions = machine.tick(reading, vms_running, now);
        let phase = machine.phase().as_str().to_string();
        let mut status = self.status.lock().unwrap();
        status.phase = phase;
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
    fn power_return_cancels_before_the_shutdown_point() {
        let mut machine = Machine::new(settings(ShutdownTrigger::BatteryPercent));
        machine.tick(Some(&reading("OB", Some(15))), 1, 10);
        // Utility power returns during the graceful window.
        let actions = machine.tick(Some(&reading("OL", Some(40))), 1, 20);
        assert!(actions.contains(&Action::CancelShutdown));
        assert!(actions.contains(&Action::AlertPowerRestored));
        assert_eq!(machine.phase(), Phase::Online);
        assert!(machine.sequence().is_none());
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
        // Terminal.
        assert!(machine
            .tick(Some(&reading("OB", Some(4))), 0, 124)
            .is_empty());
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
    fn no_cancel_after_the_app_scale_down_starts() {
        let mut machine = Machine::new(settings(ShutdownTrigger::BatteryPercent));
        machine.tick(Some(&reading("OB", Some(10))), 0, 0);
        // VMs already gone: the sequence moves to the scale-down stage.
        assert_eq!(
            machine.tick(Some(&reading("OB", Some(9))), 0, 10),
            vec![Action::ScaleDownApps]
        );
        // Power returns, but scaling down has begun: no cancel.
        let actions = machine.tick(Some(&reading("OL", Some(50))), 0, 20);
        assert!(!actions.contains(&Action::CancelShutdown));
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
