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
    test_discovery: Mutex<Option<TestDiscovery>>,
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
            test_discovery: Mutex::new(Some((disks, signatures))),
        }
    }

    /// Replace the canned discovery data at runtime (integration tests that
    /// simulate a disk changing between plan and apply).
    #[doc(hidden)]
    pub fn set_test_discovery(
        &self,
        disks: Vec<Disk>,
        signatures: std::collections::HashMap<String, Vec<String>>,
    ) {
        *self.test_discovery.lock().unwrap() = Some((disks, signatures));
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
            test_discovery: Mutex::new(None),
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
        if let Some((disks, _)) = self.test_discovery.lock().unwrap().as_ref() {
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
        if let Some((_, signatures)) = self.test_discovery.lock().unwrap().as_ref() {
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

/// The media kind a pool vdev is allowed to contain. HDDs and SSDs/NVMe are
/// never mixed in one group or vdev.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DiskKind {
    Hdd,
    Ssd,
    Unknown,
}

impl DiskKind {
    /// Parse a media-kind string fail-closed: an empty or unrecognised kind
    /// is `Unknown` (which leaves the disk unassigned), never silently HDD.
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_uppercase().as_str() {
            "HDD" => DiskKind::Hdd,
            "SSD" | "NVME" | "SD" => DiskKind::Ssd,
            _ => DiskKind::Unknown,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            DiskKind::Hdd => "HDD",
            DiskKind::Ssd => "SSD",
            DiskKind::Unknown => "UNKNOWN",
        }
    }

    fn rank(self) -> u8 {
        match self {
            DiskKind::Hdd => 0,
            DiskKind::Ssd => 1,
            DiskKind::Unknown => 2,
        }
    }
}

/// A disk presented to the storage planner. The setup handler builds these
/// from the Talos inventory, the agent's pool/importable lists and the
/// discovered filesystem signatures; everything here is read-only.
#[derive(Debug, Clone, Default)]
pub struct PlannerDisk {
    pub device_path: String,
    pub size: u64,
    pub is_system_disk: bool,
    pub model: String,
    pub serial: String,
    /// `"HDD"`, `"SSD"` or `"UNKNOWN"`.
    pub kind: String,
    pub signatures: Vec<String>,
    /// The active pool that owns this disk, if any.
    pub in_pool: Option<String>,
    /// The importable (exported) pool that owns this disk, if any.
    pub importable_pool: Option<String>,
}

/// Planner inputs that are not disk properties.
#[derive(Debug, Clone, Default)]
pub struct PlannerOptions {
    /// Base pool name (the first proposal uses it; additional kind/size groups
    /// get `-2`, `-3`, … unless already reserved).
    pub pool_name: String,
    /// When true, disks in active pools are planned too: the apply path
    /// destroys those pools only after the typed start-fresh confirmation.
    pub start_fresh: bool,
    /// Names the planner must not assign to a new pool (existing and
    /// importable pool names).
    pub reserved_pool_names: Vec<String>,
}

/// A disk that will become part of a proposed pool.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedDisk {
    pub device: String,
    pub serial: String,
    pub size: u64,
}

/// A warning attached to a planner result or plan.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanWarning {
    pub code: String,
    pub message: String,
}

impl PlanWarning {
    fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
        }
    }
}

/// A group of similar-size, same-kind disks.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskGroup {
    pub id: String,
    pub kind: String,
    pub min_size_bytes: u64,
    pub max_size_bytes: u64,
    pub disks: Vec<PlannedDisk>,
}

/// One proposed pool inside a plan.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanPool {
    pub name: String,
    pub kind: String,
    pub topology: String,
    pub disks: Vec<PlannedDisk>,
    pub usable_bytes: u64,
    pub tolerated_failures: u8,
    pub warnings: Vec<PlanWarning>,
}

/// A complete storage plan (`most-space`, `balanced`, `most-protection`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StoragePlan {
    pub id: String,
    pub description: String,
    pub pools: Vec<PlanPool>,
    /// Sum of the proposed pools' usable bytes.
    pub usable_bytes: u64,
    pub warnings: Vec<PlanWarning>,
    /// Filled by the setup endpoint; the keyed HMAC binding this exact plan and
    /// its disk serials.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consent_token: Option<String>,
}

/// A disk's planner view (assigned or unassigned, with the reason).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannerDiskView {
    pub device: String,
    pub serial: String,
    pub model: String,
    pub size: u64,
    pub kind: String,
    pub signatures: Vec<String>,
    pub has_data: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub in_pool: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub importable_pool: Option<String>,
    pub assigned: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// A disk that is not part of any plan, with the reason.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnassignedDisk {
    pub device: String,
    pub serial: String,
    pub size: u64,
    pub has_data: bool,
    pub reason: String,
}

/// The read-only output of [`VolumeAdvisor::plan`].
#[derive(Debug, Clone, Default)]
pub struct PlannerOutput {
    pub disks: Vec<PlannerDiskView>,
    pub groups: Vec<DiskGroup>,
    pub plans: BTreeMap<String, StoragePlan>,
    pub unassigned: Vec<UnassignedDisk>,
    pub warnings: Vec<PlanWarning>,
}

pub const PLAN_MOST_SPACE: &str = "most-space";
pub const PLAN_BALANCED: &str = "balanced";
pub const PLAN_MOST_PROTECTION: &str = "most-protection";

/// Two disks are "similar size" when the larger is within 10% of the smaller.
/// One tolerance is used for grouping and documented in `docs/storage-zfs.md`.
const SIMILAR_SIZE_TOLERANCE_PERCENT: u64 = 10;

fn similar_size(a: u64, b: u64) -> bool {
    let small = a.min(b);
    let large = a.max(b);
    if small == 0 {
        return large == 0;
    }
    large <= small.saturating_add(small.saturating_mul(SIMILAR_SIZE_TOLERANCE_PERCENT) / 100)
}

fn topology_for(strategy: &str, count: usize) -> &'static str {
    match strategy {
        PLAN_MOST_SPACE => "single",
        PLAN_MOST_PROTECTION => match count {
            0 | 1 => "single",
            2 | 3 => "mirror",
            _ => "raidz3",
        },
        // balanced
        _ => match count {
            0 | 1 => "single",
            2 => "mirror",
            3..=5 => "raidz1",
            _ => "raidz2",
        },
    }
}

fn topology_usable(topology: &str, count: usize, min_size: u64) -> u64 {
    let data_disks = match topology {
        "mirror" => 1,
        "raidz1" => count.saturating_sub(1),
        "raidz2" => count.saturating_sub(2),
        "raidz3" => count.saturating_sub(3),
        _ => count,
    };
    min_size.saturating_mul(data_disks as u64)
}

fn topology_tolerated(topology: &str, count: usize) -> u8 {
    match topology {
        "mirror" => count.saturating_sub(1).min(u8::MAX as usize) as u8,
        "raidz1" => 1,
        "raidz2" => 2,
        "raidz3" => 3,
        _ => 0,
    }
}

fn plan_description(strategy: &str) -> &'static str {
    match strategy {
        PLAN_MOST_SPACE => {
            "Maximum usable capacity: the disks are striped with no redundancy, so any disk failure loses the pool."
        }
        PLAN_MOST_PROTECTION => {
            "Maximum redundancy: a mirror for two or three disks, RAIDZ3 for four or more."
        }
        _ => {
            "Balanced: a mirror for two disks, RAIDZ1 for three to five disks and RAIDZ2 for six or more."
        }
    }
}

fn disk_view(d: &PlannerDisk) -> PlannerDiskView {
    PlannerDiskView {
        device: d.device_path.clone(),
        serial: d.serial.clone(),
        model: d.model.clone(),
        size: d.size,
        kind: normalize_kind(d).as_str().to_string(),
        signatures: d.signatures.clone(),
        has_data: !d.signatures.is_empty(),
        in_pool: d.in_pool.clone(),
        importable_pool: d.importable_pool.clone(),
        assigned: false,
        group: None,
        reason: None,
    }
}

fn normalize_kind(d: &PlannerDisk) -> DiskKind {
    DiskKind::parse(&d.kind)
}

/// Why a disk cannot be used by a create plan right now.
fn unassigned_reason(d: &PlannerDisk, options: &PlannerOptions) -> Option<String> {
    if d.is_system_disk {
        return Some("system disk".to_string());
    }
    let kind = normalize_kind(d);
    if kind == DiskKind::Unknown {
        return Some("disk kind could not be determined".to_string());
    }
    if d.size == 0 {
        return Some("disk size is unknown".to_string());
    }
    if let Some(pool) = d.in_pool.as_ref().filter(|_| !options.start_fresh) {
        return Some(format!("already belongs to pool {pool:?}"));
    }
    if let Some(pool) = d.importable_pool.as_ref() {
        return Some(format!(
            "belongs to importable pool {pool:?}; import it instead of creating over it"
        ));
    }
    let has_zfs_label = d.signatures.iter().any(|s| s == "zfs" || s == "zfs_member");
    if has_zfs_label && !(options.start_fresh && d.in_pool.is_some()) {
        return Some("holds a ZFS pool label; import it before reusing the disk".to_string());
    }
    None
}

impl VolumeAdvisor {
    /// Read-only storage plan: group free disks by media kind and similar
    /// size, compute the three strategies, and explain every unassigned disk.
    pub fn plan(disks: &[PlannerDisk], options: &PlannerOptions) -> PlannerOutput {
        let mut output = PlannerOutput::default();
        let mut eligible: Vec<(PlannerDisk, DiskKind)> = Vec::new();
        let mut views: Vec<PlannerDiskView> = Vec::new();
        for disk in disks {
            let mut view = disk_view(disk);
            if let Some(reason) = unassigned_reason(disk, options) {
                view.reason = Some(reason.clone());
                output.unassigned.push(UnassignedDisk {
                    device: disk.device_path.clone(),
                    serial: disk.serial.clone(),
                    size: disk.size,
                    has_data: !disk.signatures.is_empty(),
                    reason,
                });
            } else {
                view.assigned = true;
                eligible.push((disk.clone(), normalize_kind(disk)));
            }
            views.push(view);
        }

        // Warn about data-bearing disks that require explicit erase consent.
        // In a start-fresh plan an active-pool disk is treated as data even
        // when Talos reported no signature: the job will destroy its pool and
        // wipe the disk, so it needs the same explicit consent by serial.
        for (disk, _) in &eligible {
            let in_fresh_pool = options.start_fresh && disk.in_pool.is_some();
            if !disk.signatures.is_empty() || in_fresh_pool {
                let detail = if disk.signatures.is_empty() {
                    format!(
                        "member of pool {:?}",
                        disk.in_pool.as_deref().unwrap_or("unknown")
                    )
                } else {
                    disk.signatures
                        .iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let serial = if disk.serial.trim().is_empty() {
                    "unknown serial".to_string()
                } else {
                    format!("serial {}", disk.serial)
                };
                output.warnings.push(PlanWarning::new(
                    "erase_required",
                    format!(
                        "disk {} contains data ({detail}); applying requires explicit erase consent for {serial}",
                        disk.device_path
                    ),
                ));
            }
        }

        if eligible.is_empty() {
            output.warnings.push(PlanWarning::new(
                "no_free_disks",
                "no free disks are available for a new pool",
            ));
            output.disks = views;
            return output;
        }

        let has_hdd = eligible.iter().any(|(_, k)| *k == DiskKind::Hdd);
        let has_ssd = eligible.iter().any(|(_, k)| *k == DiskKind::Ssd);
        if has_hdd && has_ssd {
            output.warnings.push(PlanWarning::new(
                "mixed_kinds",
                "HDD and SSD/NVMe disks are planned in separate pools; disk kinds are never mixed in one vdev",
            ));
        }

        // Group by kind, then by similar size (sorted ascending so the group's
        // minimum is the usable-capacity floor).
        eligible.sort_by(|(a, ka), (b, kb)| {
            ka.rank()
                .cmp(&kb.rank())
                .then_with(|| a.size.cmp(&b.size))
                .then_with(|| a.device_path.cmp(&b.device_path))
        });
        let mut grouped: Vec<(DiskKind, Vec<PlannerDisk>)> = Vec::new();
        for (disk, kind) in eligible {
            let target = grouped.iter_mut().rev().find(|(group_kind, members)| {
                *group_kind == kind
                    && members
                        .first()
                        .is_some_and(|first| similar_size(first.size, disk.size))
            });
            match target {
                Some((_, members)) => members.push(disk),
                None => grouped.push((kind, vec![disk])),
            }
        }

        // Sort groups deterministically: biggest minimum size first, then kind.
        grouped.sort_by(|(ka, a), (kb, b)| {
            let amin = a.iter().map(|d| d.size).min().unwrap_or(0);
            let bmin = b.iter().map(|d| d.size).min().unwrap_or(0);
            bmin.cmp(&amin)
                .then_with(|| ka.rank().cmp(&kb.rank()))
                .then_with(|| a[0].device_path.cmp(&b[0].device_path))
        });

        let mut group_names: Vec<String> = Vec::new();
        for (kind, members) in &grouped {
            let min_size = members.iter().map(|d| d.size).min().unwrap_or(0);
            let max_size = members.iter().map(|d| d.size).max().unwrap_or(0);
            let id = format!("{}-{}", kind.as_str(), min_size);
            let mut planned: Vec<PlannedDisk> = members
                .iter()
                .map(|d| PlannedDisk {
                    device: d.device_path.clone(),
                    serial: d.serial.clone(),
                    size: d.size,
                })
                .collect();
            planned.sort_by(|a, b| a.size.cmp(&b.size).then_with(|| a.device.cmp(&b.device)));
            group_names.push(id.clone());
            output.groups.push(DiskGroup {
                id,
                kind: kind.as_str().to_string(),
                min_size_bytes: min_size,
                max_size_bytes: max_size,
                disks: planned,
            });
        }
        for view in &mut views {
            if let Some(group) = output
                .groups
                .iter()
                .find(|g| g.disks.iter().any(|d| d.device == view.device))
            {
                view.group = Some(group.id.clone());
            }
        }

        // Reserve existing/importable pool names and avoid duplicate proposals.
        let mut used: std::collections::HashSet<String> = options
            .reserved_pool_names
            .iter()
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .collect();
        let base_name = if options.pool_name.trim().is_empty() {
            "tank"
        } else {
            options.pool_name.trim()
        };
        let mut pool_names: Vec<String> = Vec::with_capacity(grouped.len());
        for (index, _) in grouped.iter().enumerate() {
            let mut candidate = if index == 0 {
                base_name.to_string()
            } else {
                format!("{base_name}-{}", index + 1)
            };
            let mut suffix = 2usize;
            while used.contains(&candidate) {
                candidate = format!("{base_name}-{}", index + suffix);
                suffix += 1;
            }
            used.insert(candidate.clone());
            pool_names.push(candidate);
        }

        for strategy in [PLAN_MOST_SPACE, PLAN_BALANCED, PLAN_MOST_PROTECTION] {
            let mut plan = StoragePlan {
                id: strategy.to_string(),
                description: plan_description(strategy).to_string(),
                pools: Vec::new(),
                usable_bytes: 0,
                warnings: Vec::new(),
                consent_token: None,
            };
            for (index, group) in output.groups.iter().enumerate() {
                let count = group.disks.len();
                let topology = topology_for(strategy, count);
                let usable = topology_usable(topology, count, group.min_size_bytes);
                let tolerated = topology_tolerated(topology, count);
                let pool_name = pool_names[index].clone();
                let mut warnings = Vec::new();
                if topology == "single" {
                    if count == 1 {
                        warnings.push(PlanWarning::new(
                            "single_disk",
                            format!(
                                "pool {pool_name:?} uses a single disk ({}): no redundancy, so a disk failure loses its data",
                                group.disks[0].device
                            ),
                        ));
                    } else {
                        warnings.push(PlanWarning::new(
                            "no_redundancy",
                            format!(
                                "pool {pool_name:?} stripes {count} disks with no redundancy; any disk failure loses the pool"
                            ),
                        ));
                    }
                }
                if group.max_size_bytes > group.min_size_bytes {
                    warnings.push(PlanWarning::new(
                        "uneven_sizes",
                        format!(
                            "pool {pool_name:?} uses disks of slightly different sizes; usable capacity is based on the smallest disk ({} bytes)",
                            group.min_size_bytes
                        ),
                    ));
                }
                plan.usable_bytes = plan.usable_bytes.saturating_add(usable);
                plan.warnings.extend(warnings.clone());
                plan.pools.push(PlanPool {
                    name: pool_name,
                    kind: group.kind.clone(),
                    topology: topology.to_string(),
                    disks: group.disks.clone(),
                    usable_bytes: usable,
                    tolerated_failures: tolerated,
                    warnings,
                });
            }
            output.plans.insert(strategy.to_string(), plan);
        }

        output.disks = views;
        output
    }

    /// Find one plan by id (`most-space`, `balanced`, `most-protection`).
    pub fn plan_by_id<'a>(output: &'a PlannerOutput, id: &str) -> Option<&'a StoragePlan> {
        output.plans.get(id)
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

    fn planner_disk(device: &str, size: u64, kind: &str, serial: &str) -> PlannerDisk {
        PlannerDisk {
            device_path: device.to_string(),
            size,
            model: "Test".to_string(),
            serial: serial.to_string(),
            kind: kind.to_string(),
            ..Default::default()
        }
    }

    fn options() -> PlannerOptions {
        PlannerOptions {
            pool_name: "tank".to_string(),
            start_fresh: false,
            reserved_pool_names: Vec::new(),
        }
    }

    #[test]
    fn planner_groups_by_kind_and_never_mixes_hdd_with_ssd_or_nvme() {
        let disks = [
            planner_disk("/dev/sda", 4_000_000_000, "HDD", "h1"),
            planner_disk("/dev/sdb", 4_000_000_000, "HDD", "h2"),
            planner_disk("/dev/nvme0n1", 4_000_000_000, "SSD", "n1"),
            planner_disk("/dev/nvme1n1", 4_000_000_000, "SSD", "n2"),
        ];
        let output = VolumeAdvisor::plan(&disks, &options());
        assert_eq!(output.groups.len(), 2, "{:?}", output.groups);
        assert_eq!(output.groups[0].kind, "HDD");
        assert_eq!(output.groups[1].kind, "SSD");
        for strategy in [PLAN_MOST_SPACE, PLAN_BALANCED, PLAN_MOST_PROTECTION] {
            let plan = output.plans.get(strategy).unwrap();
            assert_eq!(plan.pools.len(), 2);
            for pool in &plan.pools {
                let kinds: std::collections::HashSet<&str> = pool
                    .disks
                    .iter()
                    .map(|d| {
                        disks
                            .iter()
                            .find(|x| x.device_path == d.device)
                            .unwrap()
                            .kind
                            .as_str()
                    })
                    .collect();
                assert_eq!(kinds.len(), 1, "{strategy} pool mixed kinds: {kinds:?}");
            }
            assert_eq!(plan.pools[0].name, "tank");
            assert_eq!(plan.pools[1].name, "tank-2");
        }
        assert!(output.warnings.iter().any(|w| w.code == "mixed_kinds"));
    }

    #[test]
    fn planner_plan_math_covers_mirror_and_raidz_levels() {
        let s = 4_000_000_000u64;
        let mut by_count: std::collections::HashMap<usize, PlannerOutput> =
            std::collections::HashMap::new();
        for count in [1usize, 2, 3, 4, 5, 6, 11] {
            let disks: Vec<PlannerDisk> = (0..count)
                .map(|i| {
                    planner_disk(
                        &format!("/dev/sd{}", (b'a' + i as u8) as char),
                        s,
                        "HDD",
                        &format!("s{i}"),
                    )
                })
                .collect();
            by_count.insert(count, VolumeAdvisor::plan(&disks, &options()));
        }

        // 2 disks: balanced is a mirror (usable = smallest, tolerates 1).
        let two = by_count[&2].plans.get(PLAN_BALANCED).unwrap();
        assert_eq!(two.pools[0].topology, "mirror");
        assert_eq!(two.pools[0].usable_bytes, s);
        assert_eq!(two.pools[0].tolerated_failures, 1);

        // 3 disks: balanced is raidz1 (usable 2S, tolerates 1).
        let three = by_count[&3].plans.get(PLAN_BALANCED).unwrap();
        assert_eq!(three.pools[0].topology, "raidz1");
        assert_eq!(three.pools[0].usable_bytes, 2 * s);
        assert_eq!(three.pools[0].tolerated_failures, 1);

        // 6 disks: balanced is raidz2 (usable 4S, tolerates 2).
        let six = by_count[&6].plans.get(PLAN_BALANCED).unwrap();
        assert_eq!(six.pools[0].topology, "raidz2");
        assert_eq!(six.pools[0].usable_bytes, 4 * s);
        assert_eq!(six.pools[0].tolerated_failures, 2);

        // most-space stripes every disk (usable NS, tolerates 0) with a warning.
        let space = by_count[&3].plans.get(PLAN_MOST_SPACE).unwrap();
        assert_eq!(space.pools[0].topology, "single");
        assert_eq!(space.pools[0].usable_bytes, 3 * s);
        assert_eq!(space.pools[0].tolerated_failures, 0);
        assert!(space.warnings.iter().any(|w| w.code == "no_redundancy"));

        // most-protection: mirror for 2 and 3 (3-way mirror tolerates 2),
        // raidz3 from 4 disks (usable (N-3)S, tolerates 3).
        let p2 = by_count[&2].plans.get(PLAN_MOST_PROTECTION).unwrap();
        assert_eq!(p2.pools[0].topology, "mirror");
        assert_eq!(p2.pools[0].tolerated_failures, 1);
        let p3 = by_count[&3].plans.get(PLAN_MOST_PROTECTION).unwrap();
        assert_eq!(p3.pools[0].topology, "mirror");
        assert_eq!(p3.pools[0].usable_bytes, s);
        assert_eq!(p3.pools[0].tolerated_failures, 2);
        let p4 = by_count[&4].plans.get(PLAN_MOST_PROTECTION).unwrap();
        assert_eq!(p4.pools[0].topology, "raidz3");
        assert_eq!(p4.pools[0].usable_bytes, s);
        assert_eq!(p4.pools[0].tolerated_failures, 3);
        let p11 = by_count[&11].plans.get(PLAN_MOST_PROTECTION).unwrap();
        assert_eq!(p11.pools[0].topology, "raidz3");
        assert_eq!(p11.pools[0].usable_bytes, 8 * s);
        assert_eq!(p11.pools[0].tolerated_failures, 3);
    }

    #[test]
    fn planner_single_disk_plans_warn_about_no_redundancy() {
        let disks = [planner_disk("/dev/sdb", 1_000_000_000_000, "HDD", "s1")];
        let output = VolumeAdvisor::plan(&disks, &options());
        for strategy in [PLAN_MOST_SPACE, PLAN_BALANCED, PLAN_MOST_PROTECTION] {
            let plan = output.plans.get(strategy).unwrap();
            assert_eq!(plan.pools[0].topology, "single");
            assert_eq!(plan.pools[0].usable_bytes, 1_000_000_000_000);
            assert_eq!(plan.pools[0].tolerated_failures, 0);
            assert!(
                plan.warnings.iter().any(|w| w.code == "single_disk"),
                "{strategy} must warn about a single disk"
            );
        }
    }

    #[test]
    fn planner_groups_similar_sizes_and_separates_odd_disks() {
        let tb = 1_000_000_000_000u64;
        let disks = [
            planner_disk("/dev/sda", 4 * tb, "HDD", "a"),
            planner_disk("/dev/sdb", 4 * tb, "HDD", "b"),
            planner_disk("/dev/sdc", 4 * tb, "HDD", "c"),
            planner_disk("/dev/sdd", 2 * tb, "HDD", "d"),
        ];
        let output = VolumeAdvisor::plan(&disks, &options());
        assert_eq!(output.groups.len(), 2, "{:?}", output.groups);
        assert_eq!(output.groups[0].min_size_bytes, 4 * tb);
        assert_eq!(output.groups[0].disks.len(), 3);
        assert_eq!(output.groups[1].min_size_bytes, 2 * tb);
        assert_eq!(output.groups[1].disks.len(), 1);
        let balanced = output.plans.get(PLAN_BALANCED).unwrap();
        assert_eq!(balanced.pools.len(), 2);
        assert_eq!(balanced.pools[0].topology, "raidz1");
        assert_eq!(balanced.pools[0].usable_bytes, 8 * tb);
        assert_eq!(balanced.pools[1].topology, "single");
        assert_eq!(balanced.pools[1].usable_bytes, 2 * tb);
        assert!(balanced.warnings.iter().any(|w| w.code == "single_disk"));

        // A disk within 10% joins the group; one beyond it does not.
        let near = 4 * tb + 300_000_000_000; // 4.3T (within 10% of 4T)
        let far = 4 * tb + 500_000_000_000; // 4.5T (beyond 10%)
        let disks = [
            planner_disk("/dev/sda", 4 * tb, "HDD", "a"),
            planner_disk("/dev/sdb", near, "HDD", "b"),
            planner_disk("/dev/sdc", far, "HDD", "c"),
        ];
        let output = VolumeAdvisor::plan(&disks, &options());
        assert_eq!(output.groups.len(), 2, "{:?}", output.groups);
        let sizes: Vec<usize> = output.groups.iter().map(|g| g.disks.len()).collect();
        assert!(sizes.contains(&2) && sizes.contains(&1), "{sizes:?}");
    }

    #[test]
    fn planner_explains_unassigned_disks() {
        let mut system = planner_disk("/dev/sda", 1_000_000_000_000, "SSD", "sys");
        system.is_system_disk = true;
        let mut in_pool = planner_disk("/dev/sdb", 1_000_000_000_000, "HDD", "p1");
        in_pool.in_pool = Some("Data".to_string());
        let mut labelled = planner_disk("/dev/sdc", 1_000_000_000_000, "HDD", "l1");
        labelled.signatures = vec!["zfs_member".to_string()];
        let mut importable = planner_disk("/dev/sdd", 1_000_000_000_000, "HDD", "i1");
        importable.importable_pool = Some("oldpool".to_string());
        let unknown = planner_disk("/dev/sde", 1_000_000_000_000, "UNKNOWN", "u1");
        let zero = planner_disk("/dev/sdf", 0, "HDD", "z1");
        let disks = [system, in_pool, labelled, importable, unknown, zero];
        let output = VolumeAdvisor::plan(&disks, &options());
        let reason = |device: &str| {
            output
                .unassigned
                .iter()
                .find(|u| u.device == device)
                .map(|u| u.reason.clone())
                .unwrap_or_default()
        };
        assert!(reason("/dev/sda").contains("system disk"));
        assert!(reason("/dev/sdb").contains("already belongs to pool"));
        assert!(reason("/dev/sdc").contains("ZFS pool label"));
        assert!(reason("/dev/sdd").contains("importable pool"));
        assert!(reason("/dev/sde").contains("kind"));
        assert!(reason("/dev/sdf").contains("size"));
        assert!(output.plans.is_empty());
        assert!(output.warnings.iter().any(|w| w.code == "no_free_disks"));
        // Every unassigned disk also carries its reason in the disk view.
        for unassigned in &output.unassigned {
            let view = output
                .disks
                .iter()
                .find(|d| d.device == unassigned.device)
                .unwrap();
            assert!(!view.assigned);
            assert_eq!(view.reason.as_deref(), Some(unassigned.reason.as_str()));
        }
    }

    #[test]
    fn planner_start_fresh_admits_active_pool_disks_but_not_importable_ones() {
        let mut in_pool = planner_disk("/dev/sdb", 4_000_000_000, "HDD", "p1");
        in_pool.in_pool = Some("Data".to_string());
        in_pool.signatures = vec!["zfs_member".to_string()];
        let mut importable = planner_disk("/dev/sdc", 4_000_000_000, "HDD", "i1");
        importable.importable_pool = Some("oldpool".to_string());
        let mut start_options = options();
        start_options.start_fresh = true;
        let output = VolumeAdvisor::plan(&[in_pool, importable], &start_options);
        assert_eq!(output.groups.len(), 1);
        assert_eq!(output.groups[0].disks.len(), 1);
        assert_eq!(output.groups[0].disks[0].device, "/dev/sdb");
        assert!(output.warnings.iter().any(|w| w.code == "erase_required"));
    }

    #[test]
    fn disk_kind_empty_is_unknown_not_hdd() {
        assert_eq!(DiskKind::parse(""), DiskKind::Unknown);
        assert_eq!(DiskKind::parse("mystery"), DiskKind::Unknown);
        assert_eq!(DiskKind::parse("hdd"), DiskKind::Hdd);
        assert_eq!(DiskKind::parse("nvme"), DiskKind::Ssd);
        let zero = PlannerDisk::default();
        let output = VolumeAdvisor::plan(&[zero], &options());
        assert!(output.plans.is_empty());
        assert!(output.unassigned.iter().any(|u| u.reason.contains("kind")));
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
