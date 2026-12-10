//! SMART health for the node's whole disks.
//!
//! The agent image bundles a static `smartctl` (see `agent/Dockerfile.rust`).
//! It is run directly, not through `chroot /host`: the binary lives in the agent
//! image while `/dev` is the host's device tree. `-n standby` keeps a sleeping
//! disk asleep, and every call is bounded so a wedged device cannot hold the
//! agent's other routes.
//!
//! Health reads are still read-only and standby-safe. The one deliberate write
//! is a SMART self-test (FR-DHK-07): the device path is validated as an existing
//! whole disk, the test kind is a fixed enum (never a user string), a sleeping
//! disk is skipped by default, and the self-test log is read back as data.

use super::devices::is_whole_disk;
use super::runner::join_host;
use super::types::ZfsDiskHealth;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const CACHE_TTL: Duration = Duration::from_secs(30);
const DEFAULT_TIMEOUT_SECS: u64 = 10;
const DEFAULT_MAX_DISKS: usize = 64;
const MAX_CONCURRENT_PROBES: usize = 4;

/// One disk's SMART view. Optional fields are omitted when the device does not
/// report them; `available:false` means smartctl could not read the device.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SmartInfo {
    pub available: bool,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub health: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "temperatureC"
    )]
    pub temperature_c: Option<i64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "powerOnHours"
    )]
    pub power_on_hours: Option<u64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "wearPercent"
    )]
    pub wear_percent: Option<u8>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "reallocatedSectors"
    )]
    pub reallocated_sectors: Option<u64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "pendingSectors"
    )]
    pub pending_sectors: Option<u64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "uncorrectableSectors"
    )]
    pub uncorrectable_sectors: Option<u64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "mediaErrors"
    )]
    pub media_errors: Option<u64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "errorCount"
    )]
    pub error_count: Option<u64>,
    #[serde(default)]
    pub standby: bool,
    #[serde(default)]
    pub message: String,
}

impl SmartInfo {
    fn unavailable(message: impl Into<String>) -> Self {
        Self {
            available: false,
            message: message.into(),
            ..Default::default()
        }
    }
}

/// A whole disk with its SMART data and, when it belongs to a pool, its ZFS
/// vdev state.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiskHealth {
    pub device: String,
    #[serde(default)]
    pub smart: SmartInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zfs: Option<ZfsDiskHealth>,
}

/// The agent's `/api/v1/disks/health` payload.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiskHealthReport {
    #[serde(rename = "smartctlAvailable")]
    pub smartctl_available: bool,
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub disks: Vec<DiskHealth>,
}

/// The fixed SMART self-test kinds. The value is a closed enum so a caller can
/// never supply an arbitrary `smartctl` argument (FR-DHK-07).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SelfTestKind {
    Short,
    Long,
}

impl SelfTestKind {
    /// The `smartctl -t <kind>` argument.
    pub fn as_arg(self) -> &'static str {
        match self {
            SelfTestKind::Short => "short",
            SelfTestKind::Long => "long",
        }
    }

    /// Parse the wire form. Anything else is refused; there is no default.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "short" => Some(SelfTestKind::Short),
            "long" => Some(SelfTestKind::Long),
            _ => None,
        }
    }
}

/// One self-test log entry, normalized across ATA and NVMe.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SelfTestEntry {
    /// `"short"` / `"long"` / `"offline"` / `"conveyance"`, lowercased.
    #[serde(default)]
    pub kind: String,
    /// `"completed"`, `"in progress"`, or `` (unknown).
    #[serde(default)]
    pub status: String,
    /// `true` only when the device reports the test passed.
    #[serde(default)]
    pub passed: bool,
    /// ATA lifetime power-on hours at the test, when reported.
    #[serde(default)]
    pub hours: Option<u64>,
    /// The raw result string for display (e.g. "Completed without error").
    #[serde(default)]
    pub result: String,
    /// Remaining percentage while a test is in progress, when the device
    /// reports it on the entry itself (ATA).
    #[serde(
        default,
        rename = "remainingPercent",
        skip_serializing_if = "Option::is_none"
    )]
    pub remaining_percent: Option<u8>,
}

/// The `smartctl -l selftest -j` view for one disk.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SelfTestLog {
    #[serde(default)]
    pub available: bool,
    /// `true` when a self-test is running (the device reported a percentage).
    #[serde(default, rename = "inProgress")]
    pub in_progress: bool,
    /// Remaining percentage (0..=100) while running, when the device reports it.
    #[serde(
        default,
        rename = "remainingPercent",
        skip_serializing_if = "Option::is_none"
    )]
    pub remaining_percent: Option<u8>,
    /// Newest entries first, capped.
    #[serde(default)]
    pub entries: Vec<SelfTestEntry>,
    #[serde(default)]
    pub message: String,
}

/// A started self-test's acknowledgement.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SelfTestStart {
    pub started: bool,
    /// `true` when the disk was in standby and `skipStandby` left it asleep.
    #[serde(default, rename = "skippedStandby")]
    pub skipped_standby: bool,
    #[serde(default)]
    pub message: String,
}

/// The maximum number of self-test log entries returned (the device log is
/// short; this only bounds a malformed document).
const MAX_SELFTEST_ENTRIES: usize = 21;

#[derive(Clone)]
struct CachedReport {
    at: Instant,
    report: DiskHealthReport,
}

/// Runs smartctl against the host's whole disks.
pub struct SmartClient {
    host_root: PathBuf,
    bin: PathBuf,
    timeout: Duration,
    max_disks: usize,
    cache: tokio::sync::Mutex<Option<CachedReport>>,
}

impl SmartClient {
    pub fn new(
        host_root: impl Into<PathBuf>,
        bin: impl Into<PathBuf>,
        timeout: Duration,
        max_disks: usize,
    ) -> Self {
        Self {
            host_root: host_root.into(),
            bin: bin.into(),
            timeout,
            max_disks: max_disks.max(1),
            cache: tokio::sync::Mutex::new(None),
        }
    }

    /// Build from `SMARTCTL_BIN`, `SMARTCTL_TIMEOUT_SECONDS` and
    /// `SMARTCTL_MAX_DISKS`. An empty `SMARTCTL_BIN` disables SMART but keeps
    /// the ZFS half of the endpoint working.
    pub fn from_env(host_root: impl Into<PathBuf>) -> Self {
        let bin = std::env::var("SMARTCTL_BIN").unwrap_or_else(|_| "/app/smartctl".to_string());
        let timeout = std::env::var("SMARTCTL_TIMEOUT_SECONDS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|n| *n > 0)
            .map(Duration::from_secs)
            .unwrap_or(Duration::from_secs(DEFAULT_TIMEOUT_SECS));
        let max_disks = std::env::var("SMARTCTL_MAX_DISKS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(DEFAULT_MAX_DISKS);
        Self::new(host_root, bin, timeout, max_disks)
    }

    /// Scan every whole disk, reusing a report younger than 30 s.
    pub async fn scan(&self) -> DiskHealthReport {
        if let Some(cached) = self.cache.lock().await.as_ref() {
            if cached.at.elapsed() < CACHE_TTL {
                return cached.report.clone();
            }
        }
        let report = self.scan_uncached().await;
        *self.cache.lock().await = Some(CachedReport {
            at: Instant::now(),
            report: report.clone(),
        });
        report
    }

    async fn scan_uncached(&self) -> DiskHealthReport {
        if self.bin.as_os_str().is_empty() || !self.bin.exists() {
            return DiskHealthReport {
                smartctl_available: false,
                error: format!("smartctl is not available at {}", self.bin.display()),
                disks: Vec::new(),
            };
        }

        let devices = self.whole_disks();
        let probes = devices.into_iter().map(|device| async move {
            let smart = self.probe(&device).await;
            DiskHealth {
                device,
                smart,
                zfs: None,
            }
        });
        let mut disks: Vec<DiskHealth> = futures::stream::iter(probes)
            .buffer_unordered(MAX_CONCURRENT_PROBES)
            .collect()
            .await;
        disks.sort_by(|a, b| a.device.cmp(&b.device));

        DiskHealthReport {
            smartctl_available: true,
            error: String::new(),
            disks,
        }
    }

    /// Whole disks under the host's `/dev`, sorted and capped.
    fn whole_disks(&self) -> Vec<String> {
        let dev_dir = join_host(&self.host_root, "/dev");
        let Ok(entries) = std::fs::read_dir(dev_dir) else {
            return Vec::new();
        };
        let mut devices = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !is_whole_disk(&name) {
                continue;
            }
            // Real device nodes are block devices; the regular-file arm keeps
            // the hermetic test fixture usable without mknod.
            match entry.file_type() {
                Ok(ft) if std::os::unix::fs::FileTypeExt::is_block_device(&ft) || ft.is_file() => {}
                _ => continue,
            }
            devices.push(format!("/dev/{name}"));
        }
        devices.sort();
        devices.truncate(self.max_disks);
        devices
    }

    async fn probe(&self, device: &str) -> SmartInfo {
        let mut cmd = tokio::process::Command::new(&self.bin);
        cmd.arg("-j")
            .arg("-a")
            .arg("-n")
            .arg("standby")
            .arg(device)
            .kill_on_drop(true);
        match tokio::time::timeout(self.timeout, cmd.output()).await {
            Err(_) => SmartInfo::unavailable(format!(
                "smartctl timed out after {}s",
                self.timeout.as_secs()
            )),
            Ok(Err(e)) => SmartInfo::unavailable(format!("running smartctl: {e}")),
            Ok(Ok(output)) => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);
                let mut info = parse_smartctl(&stdout);
                let raw = if stdout.trim().is_empty() {
                    stderr.as_ref()
                } else {
                    stdout.as_ref()
                };
                let standby = raw.to_ascii_lowercase().contains("standby")
                    || raw.to_ascii_lowercase().contains("sleep");
                if standby && !info.available {
                    info.standby = true;
                    info.message = "device is in standby; SMART data was not read".to_string();
                } else if info.message.is_empty() && !info.available {
                    let detail = stderr.trim();
                    info.message = if detail.is_empty() {
                        "smartctl returned no SMART data".to_string()
                    } else {
                        detail.to_string()
                    };
                }
                info
            }
        }
    }

    /// Validate a caller-supplied device path as an existing whole disk under
    /// the host's `/dev`. This is the last line of defence before a self-test:
    /// it refuses aliases, traversal, partitions, non-`/dev` paths and missing
    /// nodes, and it never touches a device it did not resolve.
    pub fn validate_device(&self, device: &str) -> Result<String, String> {
        let dev = device.trim();
        if dev.is_empty() {
            return Err("device is required".to_string());
        }
        if !dev.starts_with("/dev/") {
            return Err(format!(
                "device {:?} must be an absolute path under /dev",
                device
            ));
        }
        if dev.contains("..")
            || dev.contains('\n')
            || dev.contains('\r')
            || dev.contains('\t')
            || dev.contains('\0')
        {
            return Err(format!("invalid device path {:?}", device));
        }
        // Only a plain /dev/<name>: no aliases (by-id, mapper, disk/by-path).
        let name = dev.trim_start_matches("/dev/");
        if name.is_empty() || name.contains('/') {
            return Err(format!(
                "device {:?} must be a plain /dev/<name> path, not an alias",
                device
            ));
        }
        if !is_whole_disk(name) {
            return Err(format!(
                "device {:?} is a partition or virtual device",
                device
            ));
        }
        let host = join_host(&self.host_root, dev);
        if !host.exists() {
            return Err(format!("device {} not found on the node", dev));
        }
        Ok(format!("/dev/{name}"))
    }

    /// Start a SMART short/long self-test.
    ///
    /// `skip_standby` adds `-n standby`, which leaves a sleeping disk asleep
    /// instead of spinning it up (the default). The kind is a closed enum, so
    /// no caller-controlled argument reaches `smartctl`.
    pub async fn start_self_test(
        &self,
        device: &str,
        kind: SelfTestKind,
        skip_standby: bool,
    ) -> Result<SelfTestStart, String> {
        if self.bin.as_os_str().is_empty() || !self.bin.exists() {
            return Err(format!(
                "smartctl is not available at {}",
                self.bin.display()
            ));
        }
        let device = self.validate_device(device)?;
        let mut cmd = tokio::process::Command::new(&self.bin);
        cmd.arg("-j").arg("-t").arg(kind.as_arg());
        if skip_standby {
            cmd.arg("-n").arg("standby");
        }
        cmd.arg(&device).kill_on_drop(true);

        let output = tokio::time::timeout(self.timeout, cmd.output())
            .await
            .map_err(|_| format!("smartctl timed out after {}s", self.timeout.as_secs()))?
            .map_err(|e| format!("running smartctl: {e}"))?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let raw = if stdout.trim().is_empty() {
            stderr.to_string()
        } else {
            stdout.to_string()
        };
        let lower = raw.to_ascii_lowercase();
        let standby = lower.contains("standby") || lower.contains("sleep");
        if standby && skip_standby {
            return Ok(SelfTestStart {
                started: false,
                skipped_standby: true,
                message: "device is in standby; the self-test was skipped".to_string(),
            });
        }
        // smartctl's exit status is a bitmask, not a plain pass/fail: bits 0-2
        // mean the command itself failed (parse/open/device errors), while bits
        // 3-7 (8 disk failing, 16/32 attribute thresholds, 64 error log, 128
        // self-test log errors) are device-condition flags that can be set even
        // when `-t` accepted the test. Only a command failure is an error.
        let command_failed = output
            .status
            .code()
            .map(|code| code & 0x07 != 0)
            .unwrap_or(true);
        if !command_failed {
            Ok(SelfTestStart {
                started: true,
                skipped_standby: false,
                message: if raw.trim().is_empty() {
                    format!("{} self-test started", kind.as_arg())
                } else {
                    raw.trim().to_string()
                },
            })
        } else {
            Err(format!(
                "starting the {} self-test on {} failed: {}",
                kind.as_arg(),
                device,
                raw.trim()
            ))
        }
    }

    /// Read the self-test log for one whole disk.
    pub async fn self_test_log(&self, device: &str) -> Result<SelfTestLog, String> {
        if self.bin.as_os_str().is_empty() || !self.bin.exists() {
            return Err(format!(
                "smartctl is not available at {}",
                self.bin.display()
            ));
        }
        let device = self.validate_device(device)?;
        let mut cmd = tokio::process::Command::new(&self.bin);
        cmd.arg("-j")
            .arg("-l")
            .arg("selftest")
            .arg("-n")
            .arg("standby")
            .arg(&device)
            .kill_on_drop(true);
        let output = tokio::time::timeout(self.timeout, cmd.output())
            .await
            .map_err(|_| format!("smartctl timed out after {}s", self.timeout.as_secs()))?
            .map_err(|e| format!("running smartctl: {e}"))?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let mut log = parse_self_test_log(&stdout);
        if log.message.is_empty() && !log.available {
            let raw = if stdout.trim().is_empty() {
                stderr.trim()
            } else {
                stdout.trim()
            };
            log.message = if raw.is_empty() {
                "smartctl returned no self-test log".to_string()
            } else {
                raw.to_string()
            };
        }
        Ok(log)
    }
}

/// Parse one `smartctl -j -a` document. A failing disk is data, not a command
/// failure: smartctl's exit status is a bitmask, so it is deliberately ignored
/// in favour of the JSON.
pub fn parse_smartctl(stdout: &str) -> SmartInfo {
    let Ok(json) = serde_json::from_str::<Value>(stdout) else {
        return SmartInfo::unavailable("smartctl returned invalid JSON");
    };

    let messages = smartctl_messages(&json);
    let has_device = json.get("device").is_some();
    let mut info = SmartInfo {
        available: has_device,
        message: messages.join("; "),
        ..Default::default()
    };

    let support = json.get("smart_support");
    if let Some(support) = support {
        info.enabled = support
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if support.get("available").and_then(Value::as_bool) == Some(false) {
            info.available = false;
            info.enabled = false;
            info.health = "UNKNOWN".to_string();
            if info.message.is_empty() {
                info.message = "SMART support is unavailable on this device".to_string();
            }
            return info;
        }
    }

    if let Some(status) = json.get("smart_status") {
        info.health = match status.get("passed").and_then(Value::as_bool) {
            Some(true) => "PASSED".to_string(),
            Some(false) => "FAILED".to_string(),
            None => "UNKNOWN".to_string(),
        };
    } else {
        info.health = "UNKNOWN".to_string();
    }

    info.temperature_c = json
        .get("temperature")
        .and_then(|t| t.get("current"))
        .and_then(Value::as_i64)
        .or_else(|| {
            json.get("nvme_smart_health_information_log")
                .and_then(|n| n.get("temperature"))
                .and_then(Value::as_i64)
        })
        .or_else(|| ata_raw(&json, 194).and_then(|v| i64::try_from(v).ok()))
        .or_else(|| ata_raw(&json, 190).and_then(|v| i64::try_from(v).ok()));

    info.power_on_hours = json
        .get("power_on_time")
        .and_then(|t| t.get("hours"))
        .and_then(Value::as_u64);

    if let Some(mode) = json.get("power_mode").and_then(Value::as_str) {
        let mode = mode.to_ascii_uppercase();
        info.standby = mode.contains("STANDBY") || mode.contains("SLEEP");
    }
    if info.standby && info.message.is_empty() {
        info.message = "device is in standby; SMART data was not read".to_string();
    }

    if let Some(nvme) = json.get("nvme_smart_health_information_log") {
        // NVMe SMART is always available when the log is present; smartctl does
        // not always emit a smart_support block for it.
        info.enabled = true;
        info.wear_percent = nvme
            .get("percentage_used")
            .and_then(Value::as_u64)
            .and_then(|v| u8::try_from(v).ok());
        info.media_errors = nvme.get("media_errors").and_then(Value::as_u64);
        info.error_count = nvme.get("num_err_log_entries").and_then(Value::as_u64);
    }

    info.reallocated_sectors = ata_raw(&json, 5);
    info.pending_sectors = ata_raw(&json, 197);
    info.uncorrectable_sectors = ata_raw(&json, 198);
    info.error_count = info.error_count.or_else(|| {
        json.get("ata_smart_error_log")
            .and_then(|l| l.get("summary"))
            .and_then(|s| s.get("count"))
            .and_then(Value::as_u64)
    });

    // ATA wear attributes are normalised values that start at 100 and fall as
    // the device wears. Prefer 177 (wear leveling) then 233 (media wearout).
    info.wear_percent = info
        .wear_percent
        .or_else(|| ata_normalized(&json, 177).map(|v| 100u64.saturating_sub(v) as u8))
        .or_else(|| ata_normalized(&json, 233).map(|v| 100u64.saturating_sub(v) as u8));

    if !has_device {
        info.available = false;
        if info.message.is_empty() {
            info.message = "smartctl could not read the device".to_string();
        }
    }

    info
}

fn smartctl_messages(json: &Value) -> Vec<String> {
    json.get("smartctl")
        .and_then(|s| s.get("messages"))
        .and_then(Value::as_array)
        .map(|messages| {
            messages
                .iter()
                .filter(|m| {
                    !matches!(
                        m.get("severity").and_then(Value::as_str),
                        Some("information")
                    )
                })
                .filter_map(|m| m.get("string").and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn ata_attribute(json: &Value, id: u64) -> Option<&Value> {
    json.get("ata_smart_attributes")?
        .get("table")?
        .as_array()?
        .iter()
        .find(|attr| attr.get("id").and_then(Value::as_u64) == Some(id))
}

fn ata_raw(json: &Value, id: u64) -> Option<u64> {
    let raw = ata_attribute(json, id)?.get("raw")?.get("value")?;
    raw.as_u64().or_else(|| raw.as_str()?.trim().parse().ok())
}

fn ata_normalized(json: &Value, id: u64) -> Option<u64> {
    ata_attribute(json, id)?.get("value")?.as_u64()
}

/// Map a raw self-test kind to the wire form. smartctl emits `Short`,
/// `Extended`/`Long`, `Offline` and `Conveyance` (ATA) or `short`/`extended`
/// (NVMe); the UI only needs the short/long distinction.
fn normalize_test_kind(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.starts_with("short") {
        "short".to_string()
    } else if lower.starts_with("extended") || lower.starts_with("long") {
        "long".to_string()
    } else if lower.starts_with("conveyance") {
        "conveyance".to_string()
    } else if lower.starts_with("offline") {
        "offline".to_string()
    } else {
        lower
    }
}

/// Parse one ATA or NVMe self-test log entry.
///
/// ATA entries use `type`/`status`/`lifetime_hours`; NVMe entries use
/// `self_test_code`/`self_test_result`/`power_on_hours`. Each is a
/// `{value, string}` object in modern smartctl output, but older output may emit
/// a bare string or number, so both are accepted.
fn parse_self_test_entry(value: &Value) -> Option<SelfTestEntry> {
    let kind = value
        .get("type")
        .or_else(|| value.get("self_test_code"))
        .and_then(|t| t.get("string"))
        .and_then(Value::as_str)
        .or_else(|| value.get("type").and_then(Value::as_str))
        .unwrap_or("");
    let status = value
        .get("status")
        .or_else(|| value.get("self_test_result"))
        .and_then(|s| s.get("string"))
        .and_then(Value::as_str)
        .or_else(|| value.get("status").and_then(Value::as_str))
        .unwrap_or("");
    let lower_status = status.to_ascii_lowercase();
    // A running test is not a result; only a terminal status counts.
    let in_progress = lower_status.contains("in progress");
    // smartctl reports "Completed without error" / "Completed: success" for a
    // pass and "Completed: read failure", "Aborted", "Interrupted" etc. for a
    // failure.
    let completed = lower_status.contains("completed");
    let clean = lower_status.contains("without error") || lower_status.contains("success");
    let passed = completed
        && clean
        && !lower_status.contains("fail")
        && !lower_status.contains("aborted")
        && !lower_status.contains("interrupted")
        && !lower_status.contains("fatal");
    let hours = value
        .get("lifetime_hours")
        .or_else(|| value.get("power_on_hours"))
        .or_else(|| value.get("power_on_time"))
        .and_then(|h| h.get("hours").or_else(|| h.get("value")))
        .and_then(Value::as_u64)
        .or_else(|| {
            value
                .get("lifetime_hours")
                .and_then(Value::as_u64)
                .or_else(|| value.get("power_on_hours").and_then(Value::as_u64))
                .or_else(|| value.get("power_on_time").and_then(Value::as_u64))
        });
    let remaining = value
        .get("remaining_percent")
        .and_then(Value::as_u64)
        .and_then(|p| u8::try_from(p).ok());
    let status_kind = if in_progress {
        "in progress".to_string()
    } else if completed {
        "completed".to_string()
    } else {
        lower_status.clone()
    };
    let result = remaining
        .map(|p| format!("{p}% remaining"))
        .unwrap_or_else(|| status.to_string());
    if kind.is_empty() && status.is_empty() {
        return None;
    }
    Some(SelfTestEntry {
        kind: normalize_test_kind(kind),
        status: status_kind,
        passed,
        hours,
        result: if result.is_empty() {
            status.to_string()
        } else {
            result
        },
        remaining_percent: remaining,
    })
}

/// Derive the log's in-progress flag and remaining percentage from the parsed
/// entries, newest first. `standard` is an optional ATA progress block that some
/// smartctl builds emit; it is used only when no table entry is in progress.
fn derive_progress(
    entries: &[SelfTestEntry],
    standard: Option<(bool, Option<u8>)>,
) -> (bool, Option<u8>) {
    for entry in entries {
        if entry.status == "in progress" {
            return (true, entry.remaining_percent);
        }
    }
    // smartctl places the running test first; only the first entry can be the
    // live one, so a stray older "in progress" cannot mask a completed log.
    standard.unwrap_or((false, None))
}

/// Parse `smartctl -j -l selftest`. Both ATA (`ata_smart_self_test_log`) and
/// NVMe (`nvme_self_test_log`) documents are accepted. A missing log is data,
/// not a command failure.
pub fn parse_self_test_log(stdout: &str) -> SelfTestLog {
    let Ok(json) = serde_json::from_str::<Value>(stdout) else {
        return SelfTestLog {
            available: false,
            message: "smartctl returned invalid JSON".to_string(),
            ..Default::default()
        };
    };
    if json.get("device").is_none() {
        return SelfTestLog {
            available: false,
            message: smartctl_messages(&json).join("; "),
            ..Default::default()
        };
    }

    let mut log = SelfTestLog {
        available: true,
        message: smartctl_messages(&json).join("; "),
        ..Default::default()
    };

    // NVMe: a progress operation plus a table of results.
    if let Some(nvme) = json.get("nvme_self_test_log") {
        if let Some(progress) = nvme.get("current_self_test_operation") {
            // `value == 0` is "No self-test in progress"; the string for 0 is
            // non-empty, so compare the numeric code, not the text.
            let code = progress.get("value").and_then(Value::as_u64).unwrap_or(0);
            log.in_progress = code != 0;
            if log.in_progress {
                log.remaining_percent = nvme
                    .get("self_test_remaining_percent")
                    .and_then(Value::as_u64)
                    .and_then(|p| u8::try_from(p).ok())
                    .or_else(|| {
                        nvme.get("current_self_test_completion_percent")
                            .and_then(Value::as_u64)
                            .and_then(|done| {
                                u8::try_from(100u64.saturating_sub(done).min(100)).ok()
                            })
                    });
            }
        }
        if let Some(table) = nvme.get("table").and_then(Value::as_array) {
            for entry in table.iter().take(MAX_SELFTEST_ENTRIES) {
                if let Some(parsed) = parse_self_test_entry(entry) {
                    log.entries.push(parsed);
                }
            }
        }
        // An NVMe device reports the last operation with a result even when
        // the table is absent.
        if log.entries.is_empty() {
            if let Some(result) = nvme.get("self_test_result") {
                if let Some(parsed) = parse_self_test_entry(result) {
                    log.entries.push(parsed);
                }
            }
        }
        return log;
    }

    // ATA: `table` of entries, newest first. smartctl 7.x nests the table under
    // `ata_smart_self_test_log.standard.table`; older/other builds put it
    // directly under `ata_smart_self_test_log.table`. A running test is the
    // newest entry whose status is "in progress" (with its `remaining_percent`).
    if let Some(ata) = json.get("ata_smart_self_test_log") {
        let table = ata
            .get("table")
            .or_else(|| ata.get("standard").and_then(|s| s.get("table")));
        if let Some(table) = table.and_then(Value::as_array) {
            for entry in table.iter().take(MAX_SELFTEST_ENTRIES) {
                if let Some(parsed) = parse_self_test_entry(entry) {
                    log.entries.push(parsed);
                }
            }
        }
        let (in_progress, remaining) = derive_progress(&log.entries, None);
        log.in_progress = in_progress;
        if in_progress {
            log.remaining_percent = remaining;
        }
        return log;
    }

    // `extended` self-test (older smartctl ATA document): a single result.
    if let Some(extended) = json.get("ata_smart_extended_self_test_log") {
        if let Some(table) = extended.get("table").and_then(Value::as_array) {
            for entry in table.iter().take(MAX_SELFTEST_ENTRIES) {
                if let Some(parsed) = parse_self_test_entry(entry) {
                    log.entries.push(parsed);
                }
            }
        }
        return log;
    }

    SelfTestLog {
        available: false,
        message: if log.message.is_empty() {
            "smartctl returned no self-test log".to_string()
        } else {
            log.message
        },
        ..Default::default()
    }
}

/// Whether a smartctl binary exists at `path` (used by the endpoint tests).
pub fn smartctl_available(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
mod tests {
    use super::{
        parse_self_test_log, parse_smartctl, smartctl_available, SelfTestKind, SmartClient,
    };
    use std::time::Duration;

    const ATA: &str = r#"{
      "smartctl": {"exit_status": 0, "messages": []},
      "device": {"name": "/dev/sda", "type": "ata"},
      "model_name": "WDC WD40EFRX",
      "serial_number": "WD-WCC7K0000000",
      "smart_support": {"available": true, "enabled": true},
      "smart_status": {"passed": true},
      "temperature": {"current": 34},
      "power_on_time": {"hours": 12345},
      "ata_smart_attributes": {"table": [
        {"id": 5, "name": "Reallocated_Sector_Ct", "value": 100, "raw": {"value": 0}},
        {"id": 177, "name": "Wear_Leveling_Count", "value": 92, "raw": {"value": 8}},
        {"id": 194, "name": "Temperature_Celsius", "value": 66, "raw": {"value": 34}},
        {"id": 197, "name": "Current_Pending_Sector", "value": 100, "raw": {"value": 0}},
        {"id": 198, "name": "Offline_Uncorrectable", "value": 100, "raw": {"value": 0}}
      ]},
      "ata_smart_error_log": {"summary": {"count": 2}}
    }"#;

    const NVME: &str = r#"{
      "smartctl": {"exit_status": 0},
      "device": {"name": "/dev/nvme0n1", "protocol": "NVMe"},
      "smart_support": {"available": true, "enabled": true},
      "smart_status": {"passed": true},
      "temperature": {"current": 41},
      "power_on_time": {"hours": 987},
      "nvme_smart_health_information_log": {
        "percentage_used": 4,
        "media_errors": 0,
        "num_err_log_entries": 7,
        "temperature": 41
      }
    }"#;

    #[test]
    fn parses_ata_health() {
        let info = parse_smartctl(ATA);
        assert!(info.available);
        assert!(info.enabled);
        assert_eq!(info.health, "PASSED");
        assert_eq!(info.temperature_c, Some(34));
        assert_eq!(info.power_on_hours, Some(12345));
        assert_eq!(info.wear_percent, Some(8));
        assert_eq!(info.reallocated_sectors, Some(0));
        assert_eq!(info.pending_sectors, Some(0));
        assert_eq!(info.uncorrectable_sectors, Some(0));
        assert_eq!(info.error_count, Some(2));
    }

    #[test]
    fn parses_nvme_health() {
        let info = parse_smartctl(NVME);
        assert!(info.available);
        assert_eq!(info.health, "PASSED");
        assert_eq!(info.temperature_c, Some(41));
        assert_eq!(info.wear_percent, Some(4));
        assert_eq!(info.media_errors, Some(0));
        assert_eq!(info.error_count, Some(7));
    }

    #[test]
    fn failed_disk_is_data_not_an_error() {
        let json = ATA.replace(r#""passed": true"#, r#""passed": false"#);
        let info = parse_smartctl(&json);
        assert!(info.available);
        assert_eq!(info.health, "FAILED");
    }

    #[test]
    fn standby_is_reported_without_waking() {
        let json = ATA.replace(
            r#""temperature": {"current": 34},"#,
            r#""power_mode": "STANDBY","#,
        );
        let info = parse_smartctl(&json);
        assert!(info.standby);
        assert!(info.message.contains("standby"));
    }

    #[test]
    fn unsupported_smart_is_unknown() {
        let json = ATA.replace(
            r#""smart_support": {"available": true, "enabled": true},"#,
            r#""smart_support": {"available": false, "enabled": false},"#,
        );
        let info = parse_smartctl(&json);
        assert!(!info.available);
        assert_eq!(info.health, "UNKNOWN");
        assert!(info.message.contains("unavailable"));
    }

    #[test]
    fn open_failure_is_unavailable() {
        let json = r#"{
          "smartctl": {
            "exit_status": 2,
            "messages": [{"string": "Smartctl open device: /dev/vda failed: Operation not supported", "severity": "error"}]
          }
        }"#;
        let info = parse_smartctl(json);
        assert!(!info.available);
        assert!(info.message.contains("not supported"));
    }

    #[test]
    fn invalid_json_is_unavailable() {
        let info = parse_smartctl("not json");
        assert!(!info.available);
    }

    #[test]
    fn enumerates_only_whole_disks() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("dev")).unwrap();
        for name in ["sda", "sda1", "nvme0n1", "nvme0n1p1", "loop0", "sr0"] {
            std::fs::write(dir.path().join("dev").join(name), b"").unwrap();
        }
        let client = SmartClient::new(dir.path(), "/bin/true", Duration::from_secs(1), 10);
        assert_eq!(client.whole_disks(), vec!["/dev/nvme0n1", "/dev/sda"]);
    }

    #[test]
    fn missing_binary_is_unavailable() {
        assert!(!smartctl_available(std::path::Path::new(
            "/nonexistent/smartctl"
        )));
    }

    #[tokio::test]
    async fn probe_recognizes_a_standby_message_without_json() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("smartctl");
        std::fs::write(
            &script,
            "#!/bin/sh\necho 'Device is in STANDBY mode'\nexit 2\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let client = SmartClient::new(dir.path(), script, Duration::from_secs(5), 1);
        let info = client.probe("/dev/sdb").await;
        assert!(info.standby);
        assert!(!info.available);
        assert!(info.message.contains("standby"));
    }

    // ---- Self-test log parsing and argument validation (FR-DHK-07) ---------

    // Real `smartctl 7.5 -j -l selftest` output (ATA): the table is nested
    // under `ata_smart_self_test_log.standard.table`, and the `standard` object
    // also holds `revision`/`count`, not a progress string. A running test is a
    // table entry whose status is "Self-test routine in progress".
    const ATA_SELFTEST: &str = r#"{
      "smartctl": {"exit_status": 0, "messages": []},
      "device": {"name": "/dev/sda", "type": "sat", "protocol": "ATA"},
      "ata_smart_self_test_log": {
        "standard": {
          "revision": 1,
          "table": [
            {"type": {"value": 1, "string": "Short offline"}, "status": {"value": 0, "string": "Completed without error"}, "lifetime_hours": 12345},
            {"type": {"value": 2, "string": "Extended offline"}, "status": {"value": 65, "string": "Completed: read failure"}, "lifetime_hours": 12000},
            {"type": {"value": 1, "string": "Short offline"}, "status": {"value": 0, "string": "Completed without error"}, "lifetime_hours": 11000}
          ],
          "count": 3,
          "error_count_total": 0,
          "error_count_outdated": 0
        }
      }
    }"#;

    // A running ATA test: the newest `standard.table` entry is "in progress"
    // and carries its own remaining_percent.
    const ATA_SELFTEST_RUNNING: &str = r#"{
      "smartctl": {"exit_status": 0},
      "device": {"name": "/dev/sda", "type": "sat", "protocol": "ATA"},
      "ata_smart_self_test_log": {
        "standard": {
          "revision": 1,
          "table": [
            {"type": {"value": 2, "string": "Extended offline"}, "status": {"value": 249, "string": "Self-test routine in progress"}, "remaining_percent": 70, "lifetime_hours": 13000},
            {"type": {"value": 1, "string": "Short offline"}, "status": {"value": 0, "string": "Completed without error"}, "lifetime_hours": 12900}
          ],
          "count": 2
        }
      }
    }"#;

    // The older/alternative shape some builds emit (table directly under the
    // log object) must keep parsing.
    const ATA_SELFTEST_FLAT: &str = r#"{
      "smartctl": {"exit_status": 0},
      "device": {"name": "/dev/sdb", "type": "ata"},
      "ata_smart_self_test_log": {
        "table": [
          {"type": {"value": 1, "string": "Short offline"}, "status": {"value": 0, "string": "Completed without error"}, "lifetime_hours": 500}
        ]
      }
    }"#;

    // NVMe idle: `current_self_test_operation.value == 0` ("No self-test in
    // progress"), and table entries use self_test_code/self_test_result/
    // power_on_hours.
    const NVME_IDLE: &str = r#"{
      "smartctl": {"exit_status": 0},
      "device": {"name": "/dev/nvme0n1", "protocol": "NVMe"},
      "nvme_self_test_log": {
        "current_self_test_operation": {"value": 0, "string": "No self-test in progress"},
        "self_test_remaining_percent": 60,
        "table": [
          {"self_test_code": {"value": 1, "string": "Short"}, "self_test_result": {"value": 0, "string": "Completed without error"}, "power_on_hours": 987},
          {"self_test_code": {"value": 2, "string": "Extended"}, "self_test_result": {"value": 0, "string": "Completed without error"}, "power_on_hours": 900}
        ]
      }
    }"#;

    // NVMe running: value 7 is a long/extended test in progress.
    const NVME_RUNNING: &str = r#"{
      "smartctl": {"exit_status": 0},
      "device": {"name": "/dev/nvme0n1", "protocol": "NVMe"},
      "nvme_self_test_log": {
        "current_self_test_operation": {"value": 7, "string": "Extended self-test operation"},
        "self_test_remaining_percent": 40,
        "table": [
          {"self_test_code": {"value": 1, "string": "Short"}, "self_test_result": {"value": 0, "string": "Completed without error"}, "power_on_hours": 987}
        ]
      }
    }"#;

    // NVMe failed: the last extended test completed with a failure.
    const NVME_FAILED: &str = r#"{
      "smartctl": {"exit_status": 0},
      "device": {"name": "/dev/nvme0n1", "protocol": "NVMe"},
      "nvme_self_test_log": {
        "current_self_test_operation": {"value": 0, "string": "No self-test in progress"},
        "table": [
          {"self_test_code": {"value": 2, "string": "Extended"}, "self_test_result": {"value": 5, "string": "Completed: failed segments"}, "power_on_hours": 1500}
        ]
      }
    }"#;

    #[test]
    fn parses_ata_self_test_log() {
        let log = parse_self_test_log(ATA_SELFTEST);
        assert!(log.available);
        assert!(!log.in_progress);
        assert_eq!(log.entries.len(), 3);
        assert_eq!(log.entries[0].kind, "short");
        assert!(log.entries[0].passed);
        assert_eq!(log.entries[0].hours, Some(12345));
        assert_eq!(log.entries[1].kind, "long");
        assert!(!log.entries[1].passed);
        assert_eq!(log.entries[1].status, "completed");
        assert!(log.entries[1].result.contains("read failure"));
    }

    #[test]
    fn ata_progress_comes_from_an_in_progress_table_entry() {
        let log = parse_self_test_log(ATA_SELFTEST_RUNNING);
        assert!(log.available);
        assert!(
            log.in_progress,
            "an in-progress table entry must set the flag"
        );
        assert_eq!(log.remaining_percent, Some(70));
        assert_eq!(log.entries[0].status, "in progress");
        assert_eq!(log.entries[0].kind, "long");
    }

    #[test]
    fn parses_the_flat_ata_table_shape() {
        let log = parse_self_test_log(ATA_SELFTEST_FLAT);
        assert!(log.available);
        assert_eq!(log.entries.len(), 1);
        assert_eq!(log.entries[0].kind, "short");
        assert!(log.entries[0].passed);
        assert!(!log.in_progress);
    }

    #[test]
    fn nvme_idle_is_not_running_and_table_entries_parse() {
        let log = parse_self_test_log(NVME_IDLE);
        assert!(log.available);
        assert!(!log.in_progress, "value 0 is 'No self-test in progress'");
        assert_eq!(log.remaining_percent, None);
        assert_eq!(log.entries.len(), 2);
        assert_eq!(log.entries[0].kind, "short");
        assert_eq!(log.entries[0].hours, Some(987));
        assert!(log.entries.iter().all(|e| e.passed));
    }

    #[test]
    fn nvme_running_reports_progress() {
        let log = parse_self_test_log(NVME_RUNNING);
        assert!(log.available);
        assert!(log.in_progress);
        assert_eq!(log.remaining_percent, Some(40));
    }

    #[test]
    fn nvme_failed_result_is_not_passed() {
        let log = parse_self_test_log(NVME_FAILED);
        assert!(log.available);
        assert!(!log.in_progress);
        assert_eq!(log.entries.len(), 1);
        assert_eq!(log.entries[0].kind, "long");
        assert!(!log.entries[0].passed);
        assert_eq!(log.entries[0].status, "completed");
    }

    #[tokio::test]
    async fn a_start_on_a_degrading_disk_counts_as_started() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("dev")).unwrap();
        std::fs::write(dir.path().join("dev").join("sda"), b"").unwrap();
        let script = dir.path().join("smartctl");
        // Exit 8 = bit 3 set ("disk failing") but bits 0-2 clear, so the
        // command succeeded and the test was accepted.
        std::fs::write(
            &script,
            "#!/bin/sh\necho 'Please wait 2 minutes for test to complete.'\nexit 8\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let client = SmartClient::new(dir.path(), script, Duration::from_secs(5), 1);
        let result = client
            .start_self_test("/dev/sda", SelfTestKind::Short, true)
            .await
            .unwrap();
        assert!(result.started, "bit 3 must count as a started test");
    }

    #[tokio::test]
    async fn a_start_with_a_command_error_bit_fails() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("dev")).unwrap();
        std::fs::write(dir.path().join("dev").join("sda"), b"").unwrap();
        let script = dir.path().join("smartctl");
        // Exit 1 = bit 0 set (command-line parse error).
        std::fs::write(&script, "#!/bin/sh\necho 'bad argument'\nexit 1\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let client = SmartClient::new(dir.path(), script, Duration::from_secs(5), 1);
        assert!(client
            .start_self_test("/dev/sda", SelfTestKind::Short, true)
            .await
            .is_err());
    }

    #[test]
    fn a_self_test_log_without_a_device_is_unavailable() {
        let log = parse_self_test_log(
            r#"{"smartctl":{"exit_status":2,"messages":[{"string":"open failed","severity":"error"}]}}"#,
        );
        assert!(!log.available);
        assert!(log.message.contains("open failed"));
    }

    #[test]
    fn invalid_self_test_json_is_unavailable() {
        let log = parse_self_test_log("not json");
        assert!(!log.available);
        assert_eq!(log.message, "smartctl returned invalid JSON");
    }

    #[test]
    fn self_test_kind_is_a_closed_enum() {
        assert_eq!(SelfTestKind::parse("short"), Some(SelfTestKind::Short));
        assert_eq!(SelfTestKind::parse("LONG"), Some(SelfTestKind::Long));
        assert_eq!(SelfTestKind::parse("short; rm -rf /"), None);
        assert_eq!(SelfTestKind::parse("offline"), None);
        assert_eq!(SelfTestKind::parse(""), None);
    }

    #[tokio::test]
    async fn validate_device_refuses_aliases_traversal_and_partitions() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("dev")).unwrap();
        for name in ["sda", "sda1", "nvme0n1", "nvme0n1p1"] {
            std::fs::write(dir.path().join("dev").join(name), b"").unwrap();
        }
        std::fs::create_dir_all(dir.path().join("dev/disk/by-id")).unwrap();
        std::fs::write(dir.path().join("dev/disk/by-id/foo"), b"").unwrap();
        let client = SmartClient::new(dir.path(), "/bin/true", Duration::from_secs(1), 10);

        assert_eq!(client.validate_device("/dev/sda").unwrap(), "/dev/sda");
        assert_eq!(
            client.validate_device("/dev/nvme0n1").unwrap(),
            "/dev/nvme0n1"
        );
        // Partitions, traversal, aliases, non-/dev paths and missing nodes.
        assert!(client.validate_device("/dev/sda1").is_err());
        assert!(client.validate_device("/dev/nvme0n1p1").is_err());
        assert!(client.validate_device("/dev/../etc/passwd").is_err());
        assert!(client.validate_device("/dev/disk/by-id/foo").is_err());
        assert!(client.validate_device("/etc/passwd").is_err());
        assert!(client.validate_device("/dev/sdz").is_err());
        assert!(client.validate_device("").is_err());
        assert!(client.validate_device("/dev/sda\n--help").is_err());
    }

    #[tokio::test]
    async fn start_self_test_refuses_a_bad_device_before_running() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("smartctl");
        std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let client = SmartClient::new(dir.path(), script, Duration::from_secs(5), 1);
        let err = client
            .start_self_test("/etc/passwd", SelfTestKind::Short, true)
            .await
            .unwrap_err();
        assert!(err.contains("under /dev"));
    }

    #[tokio::test]
    async fn start_self_test_skips_a_standby_disk() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("dev")).unwrap();
        std::fs::write(dir.path().join("dev").join("sda"), b"").unwrap();
        let script = dir.path().join("smartctl");
        std::fs::write(
            &script,
            "#!/bin/sh\necho 'Device is in STANDBY mode, exit(2)'\nexit 2\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let client = SmartClient::new(dir.path(), script, Duration::from_secs(5), 1);
        // A sibling test can hold the just-written script open for a moment,
        // so exec may transiently fail with ETXTBSY; retry rather than flake.
        let mut result = None;
        for _ in 0..20 {
            match client
                .start_self_test("/dev/sda", SelfTestKind::Short, true)
                .await
            {
                Ok(value) => {
                    result = Some(value);
                    break;
                }
                Err(e) if e.contains("Text file busy") => {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Err(e) => panic!("unexpected error: {e}"),
            }
        }
        let result = result.expect("smartctl script stayed busy");
        assert!(!result.started);
        assert!(result.skipped_standby);
    }

    #[tokio::test]
    async fn start_self_test_passes_the_closed_kind_not_a_user_string() {
        // A recording script proves the argv is `-j -t <kind> -n standby <dev>`
        // and that a caller string can never reach smartctl.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("dev")).unwrap();
        std::fs::write(dir.path().join("dev").join("sda"), b"").unwrap();
        let script = dir.path().join("smartctl");
        let args_file = dir.path().join("args.txt");
        std::fs::write(
            &script,
            format!("#!/bin/sh\necho \"$@\" > {}\nexit 0\n", args_file.display()),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let client = SmartClient::new(dir.path(), script, Duration::from_secs(5), 1);
        let result = client
            .start_self_test("/dev/sda", SelfTestKind::Long, true)
            .await
            .unwrap();
        assert!(result.started);
        let args = std::fs::read_to_string(&args_file).unwrap();
        assert_eq!(args.trim(), "-j -t long -n standby /dev/sda");
    }
}
