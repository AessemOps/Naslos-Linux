//! Talos adapter (port of `api/internal/talos`, using the bundled `talosctl`
//! CLI instead of the Go machinery library — the plan's decision, since there
//! is no Rust equivalent of the COSI client).
//!
//! Resolution follows the same rule as the Go client: `TALOSCONFIG` env first,
//! then `~/.talos/config`, then the in-cluster mount
//! `/var/run/secrets/talos.dev/config`. Endpoints come from `TALOS_ENDPOINTS`
//! (the chart sets it; without it the Go client fatals at startup).

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::metrics::{
    CpuCore, CpuMetrics, DiskMetrics, MemoryMetrics, NetworkInterface, NetworkMetrics, SystemInfo,
    SystemMetrics,
};

/// How long a single `talosctl` invocation may take.
const CMD_TIMEOUT: Duration = Duration::from_secs(20);

/// The Talos CLI adapter.
pub struct TalosClient {
    binary: String,
    endpoints: Vec<String>,
    nodes: Vec<String>,
    talosconfig: Option<String>,
    // Temperature probing is hardware-specific and missing paths are common
    // (the VM has no thermal zone); cache the answer so the 5 s collector does
    // not spawn a probe every tick.
    temperature_cache: Mutex<Option<(Instant, Option<f64>)>>,
    /// Canned discovery results. When set, `get_discovered_volumes` and
    /// `get_discovered_signatures` return these instead of spawning
    /// `talosctl`, so the API disk-selection guard can be exercised without a
    /// node. Built only by [`TalosClient::for_test_discovery`]; production
    /// construction leaves it `None`.
    test_discovery: Option<TestDiscovery>,
}

/// Canned discovery data for tests: the node's disks and each disk's
/// filesystem signatures, keyed by device path.
type TestDiscovery = (Vec<Disk>, std::collections::HashMap<String, Vec<String>>);

impl TalosClient {
    /// A client whose discovery calls return canned data. Used by the API
    /// integration tests that must prove the FR-STO-08 disk guard runs before
    /// an agent mutation. Not used in production.
    #[doc(hidden)]
    pub fn for_test_discovery(
        disks: Vec<Disk>,
        signatures: std::collections::HashMap<String, Vec<String>>,
    ) -> Self {
        Self {
            binary: "talosctl".to_string(),
            endpoints: Vec::new(),
            nodes: Vec::new(),
            talosconfig: None,
            temperature_cache: Mutex::new(None),
            test_discovery: Some((disks, signatures)),
        }
    }
}

impl TalosClient {
    /// Build from the environment. Returns `None` when the Talos endpoints are
    /// not configured (the API still serves; metrics collection is skipped).
    pub fn from_env() -> Option<Self> {
        let talosconfig = resolve_talosconfig();
        let mut endpoints = split_csv(&std::env::var("TALOS_ENDPOINTS").unwrap_or_default());
        if endpoints.is_empty() {
            // The chart mounts only a talosconfig (no TALOS_ENDPOINTS), and the
            // file's context carries the real node endpoints.
            if let Some(cfg) = &talosconfig {
                endpoints = endpoints_from_talosconfig(cfg);
            }
        }
        if endpoints.is_empty() {
            tracing::warn!(
                "no Talos endpoints (TALOS_ENDPOINTS or talosconfig); Talos metrics disabled"
            );
            return None;
        }
        let nodes = match std::env::var("TALOS_NODES") {
            Ok(v) if !v.is_empty() => split_csv(&v),
            _ => endpoints.clone(),
        };
        Some(Self {
            binary: std::env::var("TALOSCTL_BIN").unwrap_or_else(|_| "talosctl".to_string()),
            endpoints,
            nodes,
            talosconfig,
            temperature_cache: Mutex::new(None),
            test_discovery: None,
        })
    }

    /// The node addresses `talosctl -n` targets. The API forwards these to the
    /// upgrader Job as `TALOS_NODES`: the mounted talosconfig carries endpoints
    /// but no node list, and `etcd snapshot`/`upgrade` require one.
    pub fn nodes(&self) -> &[String] {
        &self.nodes
    }

    /// The configured Talos API endpoints (from `TALOS_ENDPOINTS` or the
    /// talosconfig context).
    pub fn endpoints(&self) -> &[String] {
        &self.endpoints
    }

    /// Assemble the common flags for every invocation.
    fn base_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(cfg) = &self.talosconfig {
            args.push("--talosconfig".into());
            args.push(cfg.clone());
        }
        for e in &self.endpoints {
            args.push("-e".into());
            args.push(e.clone());
        }
        for n in &self.nodes {
            args.push("-n".into());
            args.push(n.clone());
        }
        args
    }

    /// Run `talosctl <args>` and return stdout. Non-zero exit is an error.
    async fn run(&self, args: &[&str]) -> Result<String, String> {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        self.run_owned(&owned).await
    }

    /// Run `talosctl <args>` with an endpoint/node override for a single call.
    ///
    /// The override replaces the configured endpoints and nodes rather than
    /// appending to them: a stale talosconfig endpoint would otherwise make
    /// `talosctl` contact the old address and fail. This is what lets a change
    /// be verified and confirmed at its new address.
    pub async fn run_at(&self, endpoint: &str, args: &[&str]) -> Result<String, String> {
        let mut full = Vec::new();
        if let Some(cfg) = &self.talosconfig {
            full.push("--talosconfig".to_string());
            full.push(cfg.clone());
        }
        full.push("-e".into());
        full.push(endpoint.to_string());
        full.push("-n".into());
        full.push(endpoint.to_string());
        full.extend(args.iter().map(|s| (*s).to_string()));
        self.run_owned(&full).await
    }

    /// Run `talosctl <args>` with fully owned arguments.
    async fn run_owned(&self, args: &[String]) -> Result<String, String> {
        let mut full = self.base_args();
        full.extend(args.iter().cloned());

        let mut cmd = tokio::process::Command::new(&self.binary);
        crate::proc::scrub(&mut cmd);
        cmd.kill_on_drop(true);
        cmd.args(&full);
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        let output = tokio::time::timeout(CMD_TIMEOUT, cmd.output())
            .await
            .map_err(|_| format!("talosctl {}: timed out", args.join(" ")))?
            .map_err(|e| format!("talosctl {}: {e}", args.join(" ")))?;

        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "talosctl {} exited {}: {}",
                args.join(" "),
                output.status.code().unwrap_or(-1),
                err.trim()
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    async fn read(&self, path: &str) -> Result<String, String> {
        // `/proc/...` (no leading slash) is what `talosctl read` expects.
        let clean = path.trim_start_matches('/');
        self.run(&["read", clean]).await
    }

    /// Reboot the node through the Talos API. The request is acknowledged
    /// before the node goes down; callers must tolerate the API connection
    /// dropping immediately afterwards.
    pub async fn reboot(&self) -> Result<(), String> {
        self.run(&["reboot"]).await.map(|_| ())
    }

    /// Power the node off through the Talos API (FR-UPS-04). Like [`reboot`],
    /// the request is acknowledged before the node goes down, so the caller
    /// must tolerate the connection dropping immediately afterwards.
    pub async fn shutdown(&self) -> Result<(), String> {
        self.run(&["shutdown"]).await.map(|_| ())
    }

    /// Collect CPU, memory, disk, network and system info, tolerating per-field
    /// failures exactly like the Go `GetSystemMetrics`.
    pub async fn get_system_metrics(&self) -> SystemMetrics {
        let mut snap = SystemMetrics::default();
        if let Ok(info) = self.system_info().await {
            snap.system = info;
        }
        if let Ok(mem) = self.memory_metrics().await {
            snap.memory = mem;
        }
        if let Ok(cpu) = self.cpu_metrics().await {
            snap.cpu = cpu;
        }
        if let Ok(disk) = self.disk_metrics().await {
            snap.disk = disk;
        }
        if let Ok(net) = self.network_metrics().await {
            snap.network = net;
        }
        snap
    }

    async fn system_info(&self) -> Result<SystemInfo, String> {
        let mut info = SystemInfo {
            os: "Talos Linux".into(),
            ..Default::default()
        };
        if let Ok(out) = self.run(&["get", "version", "-o", "json"]).await {
            if let Some(spec) = first_json(&out).and_then(|v| v.get("spec").cloned()) {
                if let Some(v) = spec.get("version").and_then(|v| v.as_str()) {
                    info.talos_version = v.to_string();
                }
                if let Some(n) = spec.get("name").and_then(|v| v.as_str()) {
                    info.os = n.to_string();
                }
            }
        }
        if let Ok(uptime) = self.read("/proc/uptime").await {
            if let Some(first) = uptime.split_whitespace().next() {
                info.uptime = first.parse::<f64>().unwrap_or(0.0) as u64;
            }
        }
        if let Ok(host) = self.read("/proc/sys/kernel/hostname").await {
            info.hostname = host.trim().to_string();
        }
        if let Ok(kernel) = self.read("/proc/sys/kernel/osrelease").await {
            info.kernel = kernel.trim().to_string();
        }
        Ok(info)
    }

    async fn memory_metrics(&self) -> Result<MemoryMetrics, String> {
        let out = self.read("/proc/meminfo").await?;
        let map = parse_meminfo(&out);
        let kb = |k: &str| map.get(k).copied().unwrap_or(0) * 1024;
        let total = kb("MemTotal");
        let free = kb("MemFree");
        let available = kb("MemAvailable");
        // ZFS publishes its cache size separately; without this the dashboard
        // reports ARC as anonymous "used" memory and the operator cannot see
        // that most of the pressure is reclaimable cache. A missing arcstats
        // file (non-ZFS host) is normal and leaves both fields at zero.
        let (arc_size, arc_max) = self.zfs_arc_metrics().await.unwrap_or((0, 0));
        let used = total.saturating_sub(available);
        let usage = if total > 0 {
            used as f64 / total as f64 * 100.0
        } else {
            0.0
        };
        let swap_total = kb("SwapTotal");
        let swap_free = kb("SwapFree");
        Ok(MemoryMetrics {
            total,
            used,
            free,
            available,
            usage_percent: usage,
            swap_total,
            swap_used: swap_total.saturating_sub(swap_free),
            arc_size,
            arc_max,
        })
    }

    /// Read the ZFS ARC size and upper bound from the host kstat.
    async fn zfs_arc_metrics(&self) -> Result<(u64, u64), String> {
        let out = self.read("/proc/spl/kstat/zfs/arcstats").await?;
        Ok(parse_arcstats(&out))
    }

    async fn cpu_metrics(&self) -> Result<CpuMetrics, String> {
        let mut cpu = CpuMetrics::default();
        if let Ok(loadavg) = self.read("/proc/loadavg").await {
            let parts: Vec<&str> = loadavg.split_whitespace().collect();
            if parts.len() >= 3 {
                cpu.load_avg1 = parts[0].parse().unwrap_or(0.0);
                cpu.load_avg5 = parts[1].parse().unwrap_or(0.0);
                cpu.load_avg15 = parts[2].parse().unwrap_or(0.0);
            }
        }

        let info = self
            .read("/proc/cpuinfo")
            .await
            .map(|raw| parse_cpuinfo(&raw))
            .unwrap_or_default();

        let first = self.read("/proc/stat").await.ok();
        // A delta is the only honest way to get per-core load; a single read
        // gives the idle share since boot. Keep the second read short so the
        // 5 s collector stays responsive.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let second = self.read("/proc/stat").await.ok();

        if let Some(first_raw) = &first {
            let first = parse_proc_stat(first_raw);
            let second_map = second.as_deref().map(parse_proc_stat).unwrap_or_default();
            let have_delta = !second_map.is_empty();
            let after = if have_delta { &second_map } else { &first };

            if let (Some(before), Some(after)) = (first.get("cpu"), after.get("cpu")) {
                cpu.usage_percent = if have_delta {
                    after.usage_since(before)
                } else {
                    after.cumulative_usage()
                };
            }

            let mut cores: Vec<CpuCore> = after
                .iter()
                .filter_map(|(key, times)| {
                    let core = key.strip_prefix("cpu")?.parse::<i64>().ok()?;
                    let usage_percent = if have_delta {
                        first
                            .get(key)
                            .map(|before| times.usage_since(before))
                            .unwrap_or_else(|| times.cumulative_usage())
                    } else {
                        times.cumulative_usage()
                    };
                    Some(CpuCore {
                        core,
                        usage_percent,
                        frequency_mhz: info.frequencies.get(&core).copied(),
                    })
                })
                .collect();
            cores.sort_by_key(|c| c.core);
            cpu.per_core = cores;
        }

        cpu.model = info.model;
        cpu.cores = if cpu.per_core.is_empty() {
            info.processors
        } else {
            cpu.per_core.len() as i64
        };
        cpu.temperature_c = self.cpu_temperature().await;
        Ok(cpu)
    }

    /// Probe the host's thermal zones and CPU hwmon, cached for 30 s. A missing
    /// sensor is normal (the VM has none) and returns `None`, not an error.
    async fn cpu_temperature(&self) -> Option<f64> {
        const TTL: Duration = Duration::from_secs(30);
        if let Some((at, value)) = *self.temperature_cache.lock().unwrap() {
            if at.elapsed() < TTL {
                return value;
            }
        }
        let value = self.read_cpu_temperature().await;
        *self.temperature_cache.lock().unwrap() = Some((Instant::now(), value));
        value
    }

    async fn read_cpu_temperature(&self) -> Option<f64> {
        // Prefer a named CPU hwmon (coretemp/k10temp/…): a thermal zone can be
        // the motherboard or ambient sensor. Fall back to thermal zones only
        // when no CPU hwmon is present.
        for hwmon in 0..4 {
            let base = format!("/sys/class/hwmon/hwmon{hwmon}");
            let Ok(name) = self.read(&format!("{base}/name")).await else {
                continue;
            };
            let name = name.trim().to_ascii_lowercase();
            if !["coretemp", "k10temp", "zenpower", "cpu"]
                .iter()
                .any(|needle| name.contains(needle))
            {
                continue;
            }
            for sensor in 1..=4 {
                let path = format!("{base}/temp{sensor}_input");
                if let Ok(raw) = self.read(&path).await {
                    if let Some(temp) = parse_millidegrees(&raw) {
                        return Some(temp);
                    }
                }
            }
        }
        for zone in 0..4 {
            let path = format!("/sys/class/thermal/thermal_zone{zone}/temp");
            if let Ok(raw) = self.read(&path).await {
                if let Some(temp) = parse_millidegrees(&raw) {
                    return Some(temp);
                }
            }
        }
        None
    }

    async fn disk_metrics(&self) -> Result<DiskMetrics, String> {
        let out = self.run(&["get", "disks", "-o", "json"]).await?;
        // Talos `get disks` reports physical disks; the Go client reads the root
        // filesystem. Keep the totals conservative: sum the discovered disks.
        let mut total: u64 = 0;
        for v in all_json(&out) {
            if let Some(size) = v
                .get("spec")
                .and_then(|s| s.get("size"))
                .and_then(|s| s.as_str())
                .and_then(parse_size)
            {
                total += size;
            }
        }
        Ok(DiskMetrics {
            total,
            ..Default::default()
        })
    }

    async fn network_metrics(&self) -> Result<NetworkMetrics, String> {
        let mut net = NetworkMetrics::default();
        if let Ok(dev) = self.read("/proc/net/dev").await {
            let mut interfaces = Vec::new();
            for line in dev.lines().skip(2) {
                let Some((name, rest)) = line.split_once(':') else {
                    continue;
                };
                let name = name.trim();
                let nums: Vec<u64> = rest
                    .split_whitespace()
                    .filter_map(|v| v.parse().ok())
                    .collect();
                if nums.len() < 16 {
                    continue;
                }
                net.bytes_recv += nums[0];
                net.packets_recv += nums[1];
                net.bytes_sent += nums[8];
                net.packets_sent += nums[9];
                interfaces.push(NetworkInterface {
                    name: name.to_string(),
                    ..Default::default()
                });
            }
            net.interfaces = if interfaces.is_empty() {
                None
            } else {
                Some(interfaces)
            };
        }
        // Addresses: one per link, IPv4 preferred. Failure is non-fatal.
        if let Ok(out) = self.run(&["get", "addresses", "-o", "json"]).await {
            let by_link = addresses_by_link(&all_json(&out));
            if let Some(ifaces) = net.interfaces.as_mut() {
                for iface in ifaces.iter_mut() {
                    if let Some(addr) = by_link.get(&iface.name) {
                        iface.ip_address = addr.clone();
                    }
                }
            }
        }
        Ok(net)
    }
}

/// Node networking reads and machine-config writes used by the day-2 network
/// settings page (FR-NET). Reads are tolerant (`-o json` stream parsing);
/// writes always go through a temp file so no operator input reaches argv.
impl TalosClient {
    /// Raw `talosctl get links -o json` values.
    pub async fn links(&self) -> Result<Vec<serde_json::Value>, String> {
        let out = self.run(&["get", "links", "-o", "json"]).await?;
        Ok(all_json(&out))
    }

    /// Raw `talosctl get addresses -o json` values.
    pub async fn addresses(&self) -> Result<Vec<serde_json::Value>, String> {
        let out = self.run(&["get", "addresses", "-o", "json"]).await?;
        Ok(all_json(&out))
    }

    /// Raw `talosctl get svc -o json` values (FR-NB status reads).
    pub async fn services(&self) -> Result<Vec<serde_json::Value>, String> {
        let out = self.run(&["get", "svc", "-o", "json"]).await?;
        Ok(all_json(&out))
    }

    /// Raw `talosctl get routes -o json` values.
    pub async fn routes(&self) -> Result<Vec<serde_json::Value>, String> {
        let out = self.run(&["get", "routes", "-o", "json"]).await?;
        Ok(all_json(&out))
    }

    /// Raw `talosctl get resolvers -o json` values.
    pub async fn resolvers(&self) -> Result<Vec<serde_json::Value>, String> {
        let out = self.run(&["get", "resolvers", "-o", "json"]).await?;
        Ok(all_json(&out))
    }

    /// Raw `talosctl get ethernetstatus -o json` values (rings/features/WOL).
    pub async fn ethernet_status(&self) -> Result<Vec<serde_json::Value>, String> {
        let out = self.run(&["get", "ethernetstatus", "-o", "json"]).await?;
        Ok(all_json(&out))
    }

    /// The running machine configuration as (multi-document) YAML.
    pub async fn machine_config(&self) -> Result<String, String> {
        self.run(&["get", "machineconfig", "-o", "yaml"]).await
    }

    /// The running hostname, from the kernel.
    pub async fn hostname(&self) -> Option<String> {
        let raw = self.read("/proc/sys/kernel/hostname").await.ok()?;
        let value = raw.trim().to_string();
        (!value.is_empty()).then_some(value)
    }

    /// The machine configuration as seen from a specific address. Used to
    /// verify a change at its new address before confirming it.
    pub async fn machine_config_at(&self, endpoint: &str) -> Result<String, String> {
        self.run_at(endpoint, &["get", "machineconfig", "-o", "yaml"])
            .await
    }

    /// Negotiated link speed in Mbps from sysfs. `None` when the driver does not
    /// expose it (virtual links often do not).
    pub async fn link_speed(&self, ifname: &str) -> Option<u64> {
        let raw = self
            .read(&format!("/sys/class/net/{ifname}/speed"))
            .await
            .ok()?;
        raw.trim().parse::<u64>().ok().filter(|v| *v > 0)
    }

    /// Negotiated duplex from sysfs (`full`/`half`).
    pub async fn link_duplex(&self, ifname: &str) -> Option<String> {
        let raw = self
            .read(&format!("/sys/class/net/{ifname}/duplex"))
            .await
            .ok()?;
        let value = raw.trim().to_ascii_lowercase();
        (!value.is_empty()).then_some(value)
    }

    /// Apply a multi-document machine-config patch live.
    pub async fn patch_config(&self, patch: &str, mode: &str) -> Result<(), String> {
        self.patch_config_inner(None, patch, mode).await
    }

    /// Apply a patch while overriding the endpoint (the node may only be
    /// reachable at its new address).
    pub async fn patch_config_at(
        &self,
        endpoint: &str,
        patch: &str,
        mode: &str,
    ) -> Result<(), String> {
        self.patch_config_inner(Some(endpoint), patch, mode).await
    }

    async fn patch_config_inner(
        &self,
        endpoint: Option<&str>,
        patch: &str,
        mode: &str,
    ) -> Result<(), String> {
        let file = write_temp("patch", patch)?;
        let reference = format!("@{}", file.path().display());
        let args = [
            "patch".to_string(),
            "machineconfig".to_string(),
            "--patch".to_string(),
            reference,
            "--mode".to_string(),
            mode.to_string(),
        ];
        let result = match endpoint {
            Some(ep) => self.run_at_owned(ep, &args).await.map(|_| ()),
            None => self.run_owned(&args).await.map(|_| ()),
        };
        // The key-bearing patch must be deleted right after apply, never left
        // for the next process to find.
        drop(file);
        result
    }

    /// Apply a full machine configuration (the saved snapshot on revert).
    pub async fn replace_config(&self, config: &str, mode: &str) -> Result<(), String> {
        self.replace_config_inner(None, config, mode).await
    }

    /// Apply a full machine configuration at an explicit endpoint.
    pub async fn replace_config_at(
        &self,
        endpoint: &str,
        config: &str,
        mode: &str,
    ) -> Result<(), String> {
        self.replace_config_inner(Some(endpoint), config, mode)
            .await
    }

    async fn replace_config_inner(
        &self,
        endpoint: Option<&str>,
        config: &str,
        mode: &str,
    ) -> Result<(), String> {
        let file = write_temp("config", config)?;
        let args = [
            "apply-config".to_string(),
            "--file".to_string(),
            file.path().display().to_string(),
            "--mode".to_string(),
            mode.to_string(),
        ];
        let result = match endpoint {
            Some(ep) => self.run_at_owned(ep, &args).await.map(|_| ()),
            None => self.run_owned(&args).await.map(|_| ()),
        };
        drop(file);
        result
    }

    async fn run_at_owned(&self, endpoint: &str, args: &[String]) -> Result<String, String> {
        let mut full = Vec::new();
        if let Some(cfg) = &self.talosconfig {
            full.push("--talosconfig".to_string());
            full.push(cfg.clone());
        }
        full.push("-e".into());
        full.push(endpoint.to_string());
        full.push("-n".into());
        full.push(endpoint.to_string());
        full.extend(args.iter().cloned());
        self.run_owned(&full).await
    }
}

/// A payload file in a private (0700) temporary directory. Dropping the value
/// removes the directory and the file, so a key-bearing machine-config patch
/// never outlives the `talosctl` call.
struct PrivateTempFile {
    _dir: tempfile::TempDir,
    path: std::path::PathBuf,
}

impl PrivateTempFile {
    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for PrivateTempFile {
    fn drop(&mut self) {
        use std::io::Write;
        let metadata = match std::fs::metadata(&self.path) {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => {
                tracing::warn!("could not read the temporary patch file before wiping it: {e}");
                return;
            }
        };
        if metadata.len() == 0 {
            return;
        }
        let mut file = match std::fs::OpenOptions::new().write(true).open(&self.path) {
            Ok(file) => file,
            Err(e) => {
                tracing::warn!(
                    "could not open the temporary patch file to wipe it before unlink: {e}"
                );
                return;
            }
        };
        let zeros = vec![0u8; 8192];
        let mut remaining = metadata.len();
        let mut wipe_error = None;
        while remaining > 0 {
            let chunk = remaining.min(zeros.len() as u64) as usize;
            if let Err(e) = file.write_all(&zeros[..chunk]) {
                wipe_error = Some(e);
                break;
            }
            remaining -= chunk as u64;
        }
        if let Some(e) = wipe_error {
            tracing::warn!("could not zero-fill the temporary patch file before unlink: {e}");
        } else if let Err(e) = file.sync_all() {
            tracing::warn!("could not sync the wiped temporary patch file before unlink: {e}");
        }
    }
}

/// Write a payload to a 0600 file inside a private temp directory for a
/// `talosctl --patch @file` / `apply-config --file` argument. The file and its
/// directory are removed when the value drops.
fn write_temp(prefix: &str, data: &str) -> Result<PrivateTempFile, String> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let dir = tempfile::Builder::new()
        .prefix(&format!("naslos-{prefix}-"))
        .tempdir()
        .map_err(|e| format!("creating a private temp dir for {prefix}: {e}"))?;
    // tempfile creates 0700 directories on Unix; set it explicitly so the
    // guarantee does not depend on the crate version.
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("securing the temp {prefix} dir: {e}"))?;
    let path = dir.path().join(prefix);
    // Install the wipe-on-drop guard before any bytes reach the file so a
    // partial write or flush error still zero-fills it before TempDir unlinks.
    let guard = PrivateTempFile {
        _dir: dir,
        path: path.clone(),
    };
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| format!("creating a temp {prefix} file: {e}"))?;
    file.write_all(data.as_bytes())
        .map_err(|e| format!("writing the temp {prefix} file: {e}"))?;
    file.flush()
        .map_err(|e| format!("flushing the temp {prefix} file: {e}"))?;
    drop(file);
    Ok(guard)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct CpuTimes {
    user: u64,
    nice: u64,
    system: u64,
    idle: u64,
    iowait: u64,
    irq: u64,
    softirq: u64,
    steal: u64,
}

impl CpuTimes {
    fn total(&self) -> u64 {
        self.user
            + self.nice
            + self.system
            + self.idle
            + self.iowait
            + self.irq
            + self.softirq
            + self.steal
    }

    fn idle_total(&self) -> u64 {
        self.idle + self.iowait
    }

    fn usage_since(&self, before: &Self) -> f64 {
        let total = self.total().saturating_sub(before.total());
        let idle = self.idle_total().saturating_sub(before.idle_total());
        if total == 0 {
            0.0
        } else {
            (total.saturating_sub(idle)) as f64 / total as f64 * 100.0
        }
    }

    fn cumulative_usage(&self) -> f64 {
        let total = self.total();
        if total == 0 {
            0.0
        } else {
            (total.saturating_sub(self.idle_total())) as f64 / total as f64 * 100.0
        }
    }
}

fn parse_proc_stat(raw: &str) -> BTreeMap<String, CpuTimes> {
    raw.lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let key = parts.next()?;
            let is_core = key == "cpu"
                || key
                    .strip_prefix("cpu")
                    .map(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
                    .unwrap_or(false);
            if !is_core {
                return None;
            }
            let vals: Vec<u64> = parts.take(8).filter_map(|v| v.parse().ok()).collect();
            if vals.len() < 4 {
                return None;
            }
            let at = |i: usize| vals.get(i).copied().unwrap_or(0);
            Some((
                key.to_string(),
                CpuTimes {
                    user: at(0),
                    nice: at(1),
                    system: at(2),
                    idle: at(3),
                    iowait: at(4),
                    irq: at(5),
                    softirq: at(6),
                    steal: at(7),
                },
            ))
        })
        .collect()
}

#[derive(Debug, Clone, Default)]
struct CpuInfo {
    model: String,
    processors: i64,
    frequencies: BTreeMap<i64, u64>,
}

fn parse_cpuinfo(raw: &str) -> CpuInfo {
    let mut info = CpuInfo::default();
    let mut current: Option<i64> = None;
    for line in raw.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        if key == "processor" {
            current = value.parse().ok();
            if current.is_some() {
                info.processors += 1;
            }
        } else if key == "model name" && info.model.is_empty() {
            info.model = value.to_string();
        } else if key == "cpu MHz" {
            if let (Some(core), Ok(mhz)) = (current, value.parse::<f64>()) {
                if mhz.is_finite() && mhz > 0.0 {
                    info.frequencies.insert(core, mhz.round() as u64);
                }
            }
        }
    }
    info
}

fn parse_millidegrees(raw: &str) -> Option<f64> {
    let value: f64 = raw.trim().parse().ok()?;
    // thermal/hwmon report millidegrees; tolerate a driver that already
    // reports degrees.
    let celsius = if value.abs() > 1000.0 {
        value / 1000.0
    } else {
        value
    };
    (celsius.is_finite() && (-40.0..200.0).contains(&celsius)).then_some(celsius)
}

/// Resolve the talosconfig path exactly like the Go client's default
/// resolution: `TALOSCONFIG` env, then `~/.talos/config`, then the in-cluster
/// mount. Returns `None` to let `talosctl` apply its own default.
fn resolve_talosconfig() -> Option<String> {
    if let Ok(path) = std::env::var("TALOSCONFIG") {
        if !path.is_empty() {
            return Some(path);
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let p = format!("{home}/.talos/config");
        if std::path::Path::new(&p).exists() {
            return Some(p);
        }
    }
    let in_cluster = "/var/run/secrets/talos.dev/config";
    if std::path::Path::new(in_cluster).exists() {
        return Some(in_cluster.to_string());
    }
    None
}

/// A discovered disk (the subset of Talos's `storage.Disk` the API uses).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Disk {
    #[serde(rename = "device")]
    pub device_name: String,
    pub size: u64,
    #[serde(rename = "isSystemDisk")]
    pub system_disk: bool,
    pub model: String,
    pub serial: String,
    #[serde(rename = "busPath")]
    pub bus_path: String,
    #[serde(rename = "type")]
    pub disk_type: String,
    /// True for spinning disks; used to derive the type when Talos does not
    /// report one.
    #[serde(default)]
    pub rotational: bool,
    #[serde(default)]
    pub cdrom: bool,
}

impl TalosClient {
    /// The running Talos version (`spec.version` of `get version`).
    pub async fn get_version(&self) -> Result<String, String> {
        let out = self.run(&["get", "version", "-o", "json"]).await?;
        first_json(&out)
            .and_then(|v| {
                v.get("spec")
                    .and_then(|s| s.get("version"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            })
            .ok_or_else(|| "talosctl get version returned no spec.version".to_string())
    }

    /// Discover disks via `talosctl get disks` + `get systemdisk`. The system
    /// disk is marked so the API can exclude it.
    pub async fn get_discovered_volumes(&self) -> Result<Vec<Disk>, String> {
        if let Some((disks, _)) = &self.test_discovery {
            return Ok(disks.clone());
        }
        let disks_out = self.run(&["get", "disks", "-o", "json"]).await?;
        let system_out = self.run(&["get", "systemdisk", "-o", "json"]).await?;
        let system_dev = first_json(&system_out)
            .and_then(|v| {
                v.get("spec")
                    .and_then(|s| s.get("devPath"))
                    .and_then(|d| d.as_str())
                    .map(|s| s.to_string())
            })
            .unwrap_or_default();

        let mut disks = Vec::new();
        for v in all_json(&disks_out) {
            let Some(spec) = v.get("spec") else { continue };
            let dev = spec.get("dev_path").and_then(|s| s.as_str()).unwrap_or("");
            if dev.is_empty() {
                continue;
            }
            let rotational = spec
                .get("rotational")
                .and_then(|b| b.as_bool())
                .unwrap_or(false);
            let cdrom = spec.get("cdrom").and_then(|b| b.as_bool()).unwrap_or(false);
            let disk_type = if dev.starts_with("/dev/nvme") {
                "NVME"
            } else if rotational {
                "HDD"
            } else if dev.starts_with("/dev/loop") {
                "UNKNOWN"
            } else {
                "SSD"
            };
            disks.push(Disk {
                device_name: dev.to_string(),
                size: spec.get("size").and_then(|s| s.as_u64()).unwrap_or(0),
                system_disk: dev == system_dev,
                model: spec
                    .get("model")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string(),
                serial: spec
                    .get("serial")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string(),
                bus_path: spec
                    .get("bus_path")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string(),
                disk_type: disk_type.to_string(),
                rotational,
                cdrom,
            });
        }
        Ok(disks)
    }

    /// Filesystem signatures per whole disk, from `discoveredvolumes`.
    ///
    /// Partition signatures are attributed to their parent disk, so a disk
    /// holding an exported ZFS pool (or any filesystem) is visible before the
    /// API lets a create/add wipe it. The map key is the whole-disk path.
    pub async fn get_discovered_signatures(
        &self,
    ) -> Result<std::collections::HashMap<String, Vec<String>>, String> {
        if let Some((_, signatures)) = &self.test_discovery {
            return Ok(signatures.clone());
        }
        let out = self
            .run(&["get", "discoveredvolumes", "-o", "json"])
            .await?;
        let mut signatures: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        for v in all_json(&out) {
            let Some(spec) = v.get("spec") else { continue };
            let text = |key: &str| {
                spec.get(key)
                    .and_then(|s| s.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            };
            // `name` is the filesystem type (ext4, xfs, vfat, zfs_member, ...).
            // Talos reports a ZFS member as `zfs`; canonicalize it so the API,
            // UI and docs share one value.
            let Some(name) = text("name").map(|name| match name {
                "zfs" => "zfs_member",
                other => other,
            }) else {
                continue;
            };
            // Prefer the parent disk: `usable` is keyed by whole disk.
            let Some(target) = text("parent_dev_path")
                .or_else(|| text("parent"))
                .or_else(|| text("dev_path"))
            else {
                continue;
            };
            let entry = signatures.entry(target.to_string()).or_default();
            if !entry.iter().any(|e| e == name) {
                entry.push(name.to_string());
            }
        }
        Ok(signatures)
    }
}

/// Disk info passed to the advisor (port of `talos.DiskInfo`).
#[derive(Debug, Clone, Default)]
pub struct DiskInfo {
    pub device_path: String,
    pub size: u64,
    pub is_system_disk: bool,
    pub model: String,
    pub serial: String,
    pub is_ssd: bool,
}

/// A disk configuration recommendation (lowercase JSON keys match the UI
/// contract, `DiskWizard.svelte`).
#[derive(Debug, Clone, serde::Serialize)]
pub struct Recommendation {
    pub topology: String,
    pub disks: Vec<String>,
    pub description: String,
    #[serde(rename = "humanReadableSize")]
    pub human_readable_size: String,
}

/// Best-practice topology recommendations (port of `VolumeAdvisor`).
pub struct VolumeAdvisor;

impl VolumeAdvisor {
    pub fn recommend(disks: &[DiskInfo]) -> Result<Recommendation, String> {
        if disks.is_empty() {
            return Err("no disks provided".to_string());
        }
        let usable: Vec<&DiskInfo> = disks.iter().filter(|d| !d.is_system_disk).collect();
        let n = usable.len();
        let paths: Vec<String> = usable.iter().map(|d| d.device_path.clone()).collect();
        let (topology, description) = match n {
            0 => return Err("no disks provided".to_string()),
            1 => (
                "single",
                "Single disk — no redundancy. Use only for non-critical data or cache.",
            ),
            2 => (
                "mirror",
                "Mirror (RAID1) — maximum redundancy for 2 disks. Usable capacity = size of smallest disk.",
            ),
            3..=5 => (
                "raidz1",
                "RAIDZ1 (single parity) — good balance of capacity and redundancy for 3-5 disks.",
            ),
            6..=10 => (
                "raidz2",
                "RAIDZ2 (double parity) — recommended for 6-10 disks. Survives any 2 disk failures.",
            ),
            _ => (
                "raidz3",
                "RAIDZ3 (triple parity) — recommended for 11+ disks. Survives any 3 disk failures.",
            ),
        };
        Ok(Recommendation {
            topology: topology.to_string(),
            disks: paths,
            description: description.to_string(),
            human_readable_size: String::new(),
        })
    }
}

fn split_csv(s: &str) -> Vec<String> {
    s.split(',')
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect()
}

/// Parse `/proc/meminfo` into a kB-valued map.
pub fn parse_meminfo(out: &str) -> std::collections::HashMap<String, u64> {
    let mut map = std::collections::HashMap::new();
    for line in out.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let value = rest
            .split_whitespace()
            .next()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        map.insert(key.trim().to_string(), value);
    }
    map
}

/// Parse `/proc/spl/kstat/zfs/arcstats` into `(size, c_max)` bytes. Each data
/// row is `name type value`; malformed or missing rows leave that value at 0.
pub fn parse_arcstats(out: &str) -> (u64, u64) {
    let mut size = 0;
    let mut max = 0;
    for line in out.lines() {
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else { continue };
        let _kind = parts.next();
        let Some(value) = parts.next().and_then(|v| v.parse::<u64>().ok()) else {
            continue;
        };
        match name {
            "size" => size = value,
            "c_max" => max = value,
            _ => {}
        }
    }
    (size, max)
}

/// Pick one address per link: IPv4 over IPv6, routable over link-local, no
/// loopback (port of `addressesByLink`).
pub fn addresses_by_link(
    values: &[serde_json::Value],
) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    let mut best: std::collections::HashMap<String, u8> = std::collections::HashMap::new();
    for v in values {
        let Some(spec) = v.get("spec") else { continue };
        let link = spec.get("linkName").and_then(|s| s.as_str()).unwrap_or("");
        let addr_str = spec.get("address").and_then(|s| s.as_str()).unwrap_or("");
        if link.is_empty() {
            continue;
        }
        let Ok(net) = addr_str.parse::<ipnet::IpNet>() else {
            continue;
        };
        let addr = net.addr();
        if addr.is_loopback() || addr.is_multicast() || is_link_local(&addr) {
            continue;
        }
        let score: u8 = if addr.is_ipv4() { 1 } else { 0 };
        if best.get(link).is_some_and(|cur| *cur >= score) {
            continue;
        }
        out.insert(link.to_string(), addr.to_string());
        best.insert(link.to_string(), score);
    }
    out
}

fn is_link_local(addr: &IpAddr) -> bool {
    match addr {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0) == 0xfe80,
    }
}

/// Parse a Talos human size like `512GB` / `1.8TB` into bytes.
pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let split = s.find(|c: char| c.is_ascii_alphabetic())?;
    let (num, unit) = s.split_at(split);
    let value: f64 = num.trim().parse().ok()?;
    let mult: f64 = match unit.to_ascii_uppercase().as_str() {
        "B" => 1.0,
        "KB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        "TB" => 1e12,
        "PB" => 1e15,
        "KIB" => 1024.0,
        "MIB" => 1024.0_f64.powi(2),
        "GIB" => 1024.0_f64.powi(3),
        "TIB" => 1024.0_f64.powi(4),
        _ => return None,
    };
    Some((value * mult) as u64)
}

/// Parse the first JSON value in `out` (talosctl `-o json` can stream several).
pub fn first_json(out: &str) -> Option<serde_json::Value> {
    all_json(out).into_iter().next()
}

/// Parse every concatenated JSON value in a `talosctl -o json` stream, skipping
/// the leading `WARNING:` lines talosctl prints when client/server differ.
pub fn all_json(out: &str) -> Vec<serde_json::Value> {
    let mut values = Vec::new();
    let mut rest = out.trim_start();
    let decoder = serde_json::Deserializer::from_str(rest).into_iter::<serde_json::Value>();
    for value in decoder {
        match value {
            Ok(v) => values.push(v),
            Err(_) => break,
        }
    }
    // Fall back to scanning after any non-JSON preamble line.
    if values.is_empty() {
        if let Some(idx) = out.find('{') {
            rest = &out[idx..];
            let decoder = serde_json::Deserializer::from_str(rest).into_iter::<serde_json::Value>();
            for value in decoder.flatten() {
                values.push(value);
            }
        }
    }
    values
}

/// Read the current context's endpoints from a talosconfig file.
pub fn endpoints_from_talosconfig(path: &str) -> Vec<String> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let doc: serde_yaml::Value = match serde_yaml::from_str(&raw) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let context = doc.get("context").and_then(|v| v.as_str()).unwrap_or("");
    let contexts = doc.get("contexts").and_then(|v| v.as_mapping());
    let Some(contexts) = contexts else {
        return Vec::new();
    };
    let ctx = contexts
        .get(serde_yaml::Value::String(context.to_string()))
        .or_else(|| contexts.values().next());
    let Some(ctx) = ctx else {
        return Vec::new();
    };
    let mut out: Vec<String> = ctx
        .get("endpoints")
        .and_then(|v| v.as_sequence())
        .map(|seq| {
            seq.iter()
                .filter_map(|v| v.as_str())
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default();
    if out.is_empty() {
        if let Some(ep) = ctx.get("endpoint").and_then(|v| v.as_str()) {
            if !ep.is_empty() {
                out.push(ep.to_string());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meminfo_parses_kb() {
        let out = "MemTotal:        6042848 kB\nMemFree:         1692356 kB\nMemAvailable:    3427816 kB\nSwapTotal:             0 kB\nSwapFree:              0 kB\n";
        let m = parse_meminfo(out);
        assert_eq!(m["MemTotal"], 6042848);
        assert_eq!(m["MemAvailable"], 3427816);
    }

    #[test]
    fn arcstats_parses_size_and_max() {
        let out = "13 1 0x01 88 5312 46628037679 1309447431\nname                            type data\nsize                            4    8698923240\nc_max                           4    15597793280\nc                               4    8747485040\n";
        assert_eq!(parse_arcstats(out), (8_698_923_240, 15_597_793_280));
    }

    #[test]
    fn size_parses_units() {
        assert_eq!(parse_size("512GB"), Some(512_000_000_000));
        assert_eq!(parse_size("1GiB"), Some(1_073_741_824));
        assert_eq!(parse_size("none"), None);
    }

    #[test]
    fn addresses_prefer_ipv4_and_skip_link_local() {
        let values: Vec<serde_json::Value> = serde_json::from_str(
            r#"[
              {"spec":{"linkName":"eth0","address":"fe80::1/64"}},
              {"spec":{"linkName":"eth0","address":"192.168.1.10/24"}},
              {"spec":{"linkName":"eth0","address":"fe80::abcd/64"}}
            ]"#,
        )
        .unwrap();
        let by_link = addresses_by_link(&values);
        assert_eq!(
            by_link.get("eth0").map(String::as_str),
            Some("192.168.1.10")
        );
    }

    #[test]
    fn proc_stat_deltas_give_overall_and_per_core_usage() {
        let before =
            "cpu  100 0 100 800 0 0 0 0\ncpu0 50 0 50 400 0 0 0 0\ncpu1 50 0 50 400 0 0 0 0\n";
        let after =
            "cpu  150 0 150 900 0 0 0 0\ncpu0 75 0 75 450 0 0 0 0\ncpu1 75 0 75 450 0 0 0 0\n";
        let first = parse_proc_stat(before);
        let second = parse_proc_stat(after);
        let overall = second["cpu"].usage_since(&first["cpu"]);
        assert!((overall - 50.0).abs() < 0.01);
        let core = second["cpu0"].usage_since(&first["cpu0"]);
        assert!((core - 50.0).abs() < 0.01);
    }

    #[test]
    fn cpuinfo_parses_model_processors_and_frequency() {
        let raw = "processor\t: 0\nmodel name\t: QEMU Virtual CPU\ncpu MHz\t\t: 2400.000\n\nprocessor\t: 1\nmodel name\t: QEMU Virtual CPU\ncpu MHz\t\t: 2400.000\n";
        let info = parse_cpuinfo(raw);
        assert_eq!(info.model, "QEMU Virtual CPU");
        assert_eq!(info.processors, 2);
        assert_eq!(info.frequencies.get(&0), Some(&2400));
        assert_eq!(info.frequencies.get(&1), Some(&2400));
    }

    #[test]
    fn temperature_accepts_millidegrees_and_rejects_sentinels() {
        assert_eq!(parse_millidegrees("45000"), Some(45.0));
        assert_eq!(parse_millidegrees("45"), Some(45.0));
        assert_eq!(parse_millidegrees("-273000"), None);
        assert_eq!(parse_millidegrees("not-a-number"), None);
    }
    #[test]
    fn all_json_skips_warning_preamble() {
        let out = "WARNING: server older\n{\"a\":1}\n{\"b\":2}\n";
        let v = all_json(out);
        assert_eq!(v.len(), 2);
        assert_eq!(v[0]["a"], 1);
    }

    fn write_talosconfig(dir: &std::path::Path, contents: &str) -> String {
        let path = dir.join("talosconfig");
        std::fs::write(&path, contents).unwrap();
        path.display().to_string()
    }

    #[test]
    fn talosconfig_endpoints_come_from_the_named_context() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_talosconfig(
            dir.path(),
            "context: prod\n\
             contexts:\n  \
               prod:\n    \
                 endpoints:\n      - \"10.0.0.1\"\n      - \"10.0.0.2\"\n  \
               other:\n    \
                 endpoints:\n      - \"10.0.0.9\"\n",
        );
        assert_eq!(
            endpoints_from_talosconfig(&path),
            vec!["10.0.0.1".to_string(), "10.0.0.2".to_string()]
        );
    }

    #[test]
    fn talosconfig_unknown_context_falls_back_to_the_first_context() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_talosconfig(
            dir.path(),
            "context: missing\n\
             contexts:\n  \
               first:\n    \
                 endpoints:\n      - \"10.0.0.7\"\n  \
               second:\n    \
                 endpoints:\n      - \"10.0.0.8\"\n",
        );
        assert_eq!(
            endpoints_from_talosconfig(&path),
            vec!["10.0.0.7".to_string()]
        );
    }

    #[test]
    fn talosconfig_missing_file_has_no_endpoints() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("absent").display().to_string();
        assert!(endpoints_from_talosconfig(&path).is_empty());
    }

    #[test]
    fn talosconfig_invalid_yaml_has_no_endpoints() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_talosconfig(dir.path(), "context: [unterminated\ncontexts: {}\n");
        assert!(endpoints_from_talosconfig(&path).is_empty());
    }

    #[test]
    fn talosconfig_without_contexts_has_no_endpoints() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_talosconfig(dir.path(), "context: prod\n");
        assert!(endpoints_from_talosconfig(&path).is_empty());
    }

    #[test]
    fn talosconfig_drops_non_string_endpoints() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_talosconfig(
            dir.path(),
            "context: prod\n\
             contexts:\n  \
               prod:\n    \
                 endpoints:\n      - \"10.0.0.3\"\n      - 42\n      - null\n",
        );
        assert_eq!(
            endpoints_from_talosconfig(&path),
            vec!["10.0.0.3".to_string()]
        );
    }

    fn disk(path: &str, is_system_disk: bool) -> DiskInfo {
        DiskInfo {
            device_path: path.to_string(),
            is_system_disk,
            ..Default::default()
        }
    }

    #[test]
    fn volume_advisor_rejects_an_empty_disk_list() {
        assert_eq!(
            VolumeAdvisor::recommend(&[]).unwrap_err(),
            "no disks provided"
        );
    }

    #[test]
    fn volume_advisor_rejects_a_list_of_only_system_disks() {
        let disks = [disk("/dev/sda", true), disk("/dev/sdb", true)];
        assert_eq!(
            VolumeAdvisor::recommend(&disks).unwrap_err(),
            "no disks provided"
        );
    }

    #[test]
    fn volume_advisor_ignores_system_disks_and_keeps_the_usable_paths() {
        let disks = [
            disk("/dev/sda", true),
            disk("/dev/sdb", false),
            disk("/dev/sdc", false),
        ];
        let recommendation = VolumeAdvisor::recommend(&disks).unwrap();
        assert_eq!(recommendation.topology, "mirror");
        assert_eq!(
            recommendation.disks,
            vec!["/dev/sdb".to_string(), "/dev/sdc".to_string()]
        );
        assert!(recommendation.human_readable_size.is_empty());
    }

    #[test]
    fn volume_advisor_maps_usable_disk_counts_to_topologies() {
        let cases: [(usize, &str); 8] = [
            (1, "single"),
            (2, "mirror"),
            (3, "raidz1"),
            (5, "raidz1"),
            (6, "raidz2"),
            (10, "raidz2"),
            (11, "raidz3"),
            (12, "raidz3"),
        ];
        for (count, topology) in cases {
            let disks: Vec<DiskInfo> = (0..count)
                .map(|i| disk(&format!("/dev/sd{}", (b'a' + i as u8) as char), false))
                .collect();
            let recommendation = VolumeAdvisor::recommend(&disks).unwrap();
            assert_eq!(recommendation.topology, topology, "{count} disks");
            let expected: Vec<String> = (0..count)
                .map(|i| format!("/dev/sd{}", (b'a' + i as u8) as char))
                .collect();
            assert_eq!(recommendation.disks, expected);
            assert!(recommendation.human_readable_size.is_empty());
        }
    }
    #[test]
    fn write_temp_is_0600_in_a_private_directory_and_deletes_on_drop() {
        use std::os::unix::fs::PermissionsExt;
        let file = write_temp("patch", "secret: value\n").unwrap();
        let path = file.path().to_path_buf();
        let dir = path.parent().unwrap().to_path_buf();
        let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600);
        assert_eq!(dir_mode, 0o700);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "secret: value\n");
        drop(file);
        assert!(!path.exists(), "the patch file must be deleted on drop");
        assert!(!dir.exists(), "the private temp dir must be cleaned up");
    }

    #[test]
    fn write_temp_zero_fills_the_patch_before_unlink() {
        use std::io::{Read, Seek, SeekFrom};
        let file = write_temp("patch", "key-material-123").unwrap();
        let path = file.path().to_path_buf();
        let mut reader = std::fs::File::open(&path).unwrap();
        drop(file);
        assert!(!path.exists(), "the patch file must be unlinked");
        reader.seek(SeekFrom::Start(0)).unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes.len(), "key-material-123".len());
        assert!(
            bytes.iter().all(|byte| *byte == 0),
            "the patch bytes must be zero-filled before unlink: {bytes:?}"
        );
    }
}
