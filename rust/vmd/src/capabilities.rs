//! Hardware preflight (FR-VMT): what the node can run.

use crate::args::detect_firmware;
use crate::model::valid_bridge_name;
use serde::Serialize;
use std::path::Path;

/// One usable LAN bridge reported to the API/UI (FR-VMT-04a).
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct BridgeInfo {
    pub name: String,
    pub members: Vec<String>,
    pub mtu: u32,
    pub up: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Capabilities {
    pub kvm: bool,
    #[serde(rename = "cpuModel")]
    pub cpu_model: String,
    pub nested: bool,
    pub nics: Vec<String>,
    /// The supervisor image ships an OVMF Secure Boot code/vars pair.
    #[serde(rename = "secureBoot")]
    pub secure_boot: bool,
    /// The supervisor image ships `swtpm` for a per-VM TPM 2.0.
    #[serde(rename = "tpm")]
    pub tpm: bool,
    /// Bridges configured in `VMD_LAN_BRIDGES` that exist as bridge links and
    /// are allowed by `/etc/qemu/bridge.conf`.
    pub bridges: Vec<BridgeInfo>,
    /// Whether a `lan` VM can start: at least one usable bridge, an executable
    /// `qemu-bridge-helper`, and a usable `/dev/net/tun`.
    #[serde(rename = "lanReady")]
    pub lan_ready: bool,
}

/// Parse the `VMD_LAN_BRIDGES` allow-list (comma-separated). Invalid or
/// duplicate names are dropped; an empty/unset value means LAN is refused.
pub fn parse_lan_bridges(raw: &str) -> Vec<String> {
    let mut bridges = Vec::new();
    for part in raw.split(',') {
        let name = part.trim();
        if name.is_empty() {
            continue;
        }
        if !valid_bridge_name(name) {
            tracing::warn!("ignoring invalid VMD_LAN_BRIDGES entry {name:?}");
            continue;
        }
        if !bridges.iter().any(|existing| existing == name) {
            bridges.push(name.to_string());
        }
    }
    bridges
}

/// The configured allow-list from the environment (empty when unset).
pub fn configured_lan_bridges() -> Vec<String> {
    std::env::var("VMD_LAN_BRIDGES")
        .map(|raw| parse_lan_bridges(&raw))
        .unwrap_or_default()
}

/// The helper's ACL is deny-by-default: a bridge is usable only when
/// `bridge.conf` has an `allow <name>` line for it.
pub fn bridge_allowed_in_conf(conf: &str, name: &str) -> bool {
    conf.lines().any(|line| {
        let mut parts = line.split_whitespace();
        matches!(parts.next(), Some("allow")) && parts.next() == Some(name)
    })
}

/// Intersect the configured allow-list with bridge links present in sysfs and
/// entries allowed by `bridge.conf`.
pub fn probe_bridges(allow: &[String], sysfs_net: &Path, bridge_conf: &Path) -> Vec<BridgeInfo> {
    let conf = std::fs::read_to_string(bridge_conf).unwrap_or_default();
    let mut bridges = Vec::new();
    for name in allow {
        let dir = sysfs_net.join(name);
        if !dir.join("bridge").is_dir() || !bridge_allowed_in_conf(&conf, name) {
            continue;
        }
        let mut members = Vec::new();
        if let Ok(entries) = std::fs::read_dir(dir.join("brif")) {
            for entry in entries.flatten() {
                members.push(entry.file_name().to_string_lossy().to_string());
            }
        }
        members.sort();
        let mtu = std::fs::read_to_string(dir.join("mtu"))
            .ok()
            .and_then(|value| value.trim().parse().ok())
            .unwrap_or(1500);
        let up = std::fs::read_to_string(dir.join("flags"))
            .ok()
            .and_then(|value| {
                let value = value.trim();
                let value = value.strip_prefix("0x").unwrap_or(value);
                u32::from_str_radix(value, 16).ok()
            })
            .map(|flags| flags & 0x1 != 0)
            .unwrap_or(false);
        bridges.push(BridgeInfo {
            name: name.clone(),
            members,
            mtu,
            up,
        });
    }
    bridges.sort_by(|a, b| a.name.cmp(&b.name));
    bridges
}

/// Whether the bridge helper binary exists and is executable.
pub fn helper_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// `/dev/net/tun` must be usable before a LAN VM can start. The chart mounts a
/// pod-local `emptyDir` at `/dev/net` whenever `virt.lanBridges` is non-empty,
/// which shadows any host `/dev/net/tun`, so the device node is normally absent
/// inside the pod and is created here with `mknod c 10 200` in that private
/// mount (the privileged pod has `CAP_MKNOD`; host `/dev` is never written). An
/// existing node in the pod-local mount is reused and only opened. Any failure
/// is reported as an error; the caller fails closed. Only called when a bridge
/// and helper are configured.
pub fn tun_usable(device: &Path) -> Result<(), String> {
    if !device.exists() {
        if let Some(parent) = device.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("creating {}: {e}", parent.display()))?;
        }
        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt;
            let path = CString::new(device.as_os_str().as_bytes())
                .map_err(|_| format!("{} contains a NUL byte", device.display()))?;
            let mode = (libc::S_IFCHR | 0o666) as libc::mode_t;
            let dev = libc::makedev(10, 200);
            // SAFETY: `path` is a valid NUL-terminated path and `mknod` has no
            // memory-safety preconditions beyond it.
            let ret = unsafe { libc::mknod(path.as_ptr(), mode, dev) };
            if ret != 0 {
                return Err(format!(
                    "creating {} (char 10:200): {}",
                    device.display(),
                    std::io::Error::last_os_error()
                ));
            }
        }
    }
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(device)
        .map(|_| ())
        .map_err(|e| format!("opening {}: {e}", device.display()))
}

/// Compute the usable bridge list and `lanReady` from explicit paths so tests
/// can point at fixtures. A missing helper or unusable tun device fails closed.
pub fn lan_status(
    allow: &[String],
    sysfs_net: &Path,
    bridge_conf: &Path,
    helper: &Path,
    tun_device: &Path,
) -> (Vec<BridgeInfo>, bool) {
    let bridges = probe_bridges(allow, sysfs_net, bridge_conf);
    // With no configured bridge (the chart default), do not touch /dev/net at
    // all: capabilities are polled by the UI and checked at startup.
    if bridges.is_empty() {
        return (bridges, false);
    }
    if !helper_executable(helper) {
        tracing::warn!(
            "LAN mode unavailable: bridge helper {} is missing or not executable",
            helper.display()
        );
        return (bridges, false);
    }
    let tun_ok = match tun_usable(tun_device) {
        Ok(()) => true,
        Err(reason) => {
            tracing::warn!("LAN mode unavailable: {reason}");
            false
        }
    };
    (bridges, tun_ok)
}

/// Detect the node's virtualization capabilities.
pub fn detect() -> Capabilities {
    let kvm = Path::new("/dev/kvm").exists();
    let cpu_model = std::fs::read_to_string("/proc/cpuinfo")
        .map(|content| {
            content
                .lines()
                .find_map(|line| {
                    line.strip_prefix("model name").and_then(|rest| {
                        let value =
                            rest.trim_start_matches(|c: char| c == ':' || c.is_whitespace());
                        (!value.is_empty()).then_some(value.to_string())
                    })
                })
                .unwrap_or_default()
        })
        .unwrap_or_default();
    let nested = ["kvm_intel", "kvm_amd"].iter().any(|module| {
        std::fs::read_to_string(format!("/sys/module/{module}/parameters/nested"))
            .map(|value| {
                let value = value.trim();
                value == "Y" || value == "1"
            })
            .unwrap_or(false)
    });
    let allow = configured_lan_bridges();
    let helper = std::path::PathBuf::from(crate::model::bridge_helper_binary());
    let (bridges, lan_ready) = lan_status(
        &allow,
        Path::new("/sys/class/net"),
        Path::new("/etc/qemu/bridge.conf"),
        &helper,
        Path::new("/dev/net/tun"),
    );
    Capabilities {
        kvm,
        cpu_model,
        nested,
        nics: physical_nics(),
        secure_boot: detect_firmware().secure_boot_available(),
        tpm: crate::model::swtpm_available(),
        bridges,
        lan_ready,
    }
}

/// Physical (`ether`) links: everything under /sys/class/net that is not
/// virtual. Loopback, veths, bridges and taps live under /devices/virtual.
pub fn physical_nics() -> Vec<String> {
    let mut nics = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/sys/class/net") {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name == "lo" {
                continue;
            }
            let is_virtual = entry
                .path()
                .read_link()
                .map(|target| target.to_string_lossy().contains("/devices/virtual/"))
                .unwrap_or(true);
            if !is_virtual {
                nics.push(name);
            }
        }
    }
    nics.sort();
    nics
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn detect_reports_something_on_any_host() {
        let caps = detect();
        // A dev machine may lack /dev/kvm; the fields must still be sane.
        assert!(
            !caps.cpu_model.is_empty(),
            "/proc/cpuinfo should yield a model name on x86"
        );
        assert!(caps.nics.iter().all(|n| n != "lo"));
        assert!(caps.nics.iter().all(|n| !n.contains('/')));
        // The field is always present and never inferred from a plain pair.
        let _ = caps.secure_boot;
        // Likewise for TPM: it reflects whether swtpm is on PATH.
        let _ = caps.tpm;
        // LAN readiness is always present and false without configured bridges.
        let _ = caps.lan_ready;
    }

    #[test]
    fn parse_lan_bridges_validates_and_dedupes() {
        assert_eq!(
            parse_lan_bridges(" br0 , br1,br0 ,, ../bad,Br2, br_ok "),
            vec!["br0".to_string(), "br1".to_string(), "br_ok".to_string()]
        );
        assert!(parse_lan_bridges("").is_empty());
        assert!(parse_lan_bridges("../../etc").is_empty());
    }

    #[test]
    fn bridge_conf_is_deny_by_default() {
        let conf = "# comment\nallow br0\ninclude /etc/qemu/other.conf\n";
        assert!(bridge_allowed_in_conf(conf, "br0"));
        assert!(!bridge_allowed_in_conf(conf, "br1"));
        assert!(!bridge_allowed_in_conf("", "br0"));
        assert!(!bridge_allowed_in_conf("deny br0", "br0"));
        assert!(!bridge_allowed_in_conf("all br0", "br0"));
    }

    struct Fixture {
        _root: tempfile::TempDir,
        sysfs: std::path::PathBuf,
        conf: std::path::PathBuf,
        helper: std::path::PathBuf,
        tun: std::path::PathBuf,
    }

    fn fixture() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let sysfs = root.path().join("sys-net");
        std::fs::create_dir_all(sysfs.join("br0/bridge")).unwrap();
        std::fs::create_dir_all(sysfs.join("br0/brif/eth0.20")).unwrap();
        std::fs::write(sysfs.join("br0/mtu"), "1500\n").unwrap();
        std::fs::write(sysfs.join("br0/flags"), "0x1003\n").unwrap();
        // Present as a bridge link, but not in bridge.conf.
        std::fs::create_dir_all(sysfs.join("br1/bridge")).unwrap();
        // A plain link, not a bridge.
        std::fs::create_dir_all(sysfs.join("eth0")).unwrap();
        let conf = root.path().join("bridge.conf");
        std::fs::write(&conf, "allow br0\n").unwrap();
        let helper = root.path().join("qemu-bridge-helper");
        std::fs::write(&helper, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tun_dir = root.path().join("dev/net");
        std::fs::create_dir_all(&tun_dir).unwrap();
        let tun = tun_dir.join("tun");
        std::fs::write(&tun, b"").unwrap();
        Fixture {
            _root: root,
            sysfs,
            conf,
            helper,
            tun,
        }
    }

    #[test]
    fn bridges_are_intersected_with_sysfs_and_bridge_conf() {
        let f = fixture();
        let allow = vec![
            "br0".to_string(),
            "br1".to_string(),
            "eth0".to_string(),
            "missing".to_string(),
        ];
        let bridges = probe_bridges(&allow, &f.sysfs, &f.conf);
        assert_eq!(
            bridges,
            vec![BridgeInfo {
                name: "br0".into(),
                members: vec!["eth0.20".into()],
                mtu: 1500,
                up: true,
            }]
        );
    }

    #[test]
    fn lan_ready_requires_a_bridge_helper_and_tun() {
        let f = fixture();
        let allow = vec!["br0".to_string()];
        let (bridges, ready) = lan_status(&allow, &f.sysfs, &f.conf, &f.helper, &f.tun);
        assert_eq!(bridges.len(), 1);
        assert!(ready);

        // No configured bridge: LAN refused even with helper and tun present,
        // and the unusable tun path is not touched when there is nothing to do.
        let blocker = f.sysfs.join("not-a-dir");
        std::fs::write(&blocker, b"x").unwrap();
        let bad_tun = blocker.join("net/tun");
        let (bridges, ready) = lan_status(&[], &f.sysfs, &f.conf, &f.helper, &bad_tun);
        assert!(bridges.is_empty());
        assert!(!ready);
        assert!(
            !bad_tun.exists(),
            "lan_status must not probe tun without bridges"
        );

        // Configured bridge absent from bridge.conf: refused.
        let allow_denied = vec!["br1".to_string()];
        let (bridges, ready) = lan_status(&allow_denied, &f.sysfs, &f.conf, &f.helper, &f.tun);
        assert!(bridges.is_empty());
        assert!(!ready);

        // Missing helper executable: fail closed even with a usable bridge, and
        // without probing tun.
        let missing_helper = f.sysfs.join("no-helper");
        let (bridges, ready) = lan_status(&allow, &f.sysfs, &f.conf, &missing_helper, &bad_tun);
        assert_eq!(bridges.len(), 1);
        assert!(!ready);
        assert!(
            !bad_tun.exists(),
            "lan_status must not probe tun without a helper"
        );

        // Unusable tun (a path under a regular file cannot be created, so
        // both the mknod fallback and the open fail): fail closed.
        let (bridges, ready) = lan_status(&allow, &f.sysfs, &f.conf, &f.helper, &bad_tun);
        assert_eq!(bridges.len(), 1);
        assert!(!ready);
    }

    #[test]
    fn tun_probe_rejects_a_non_device_and_accepts_a_fixture() {
        let root = tempfile::tempdir().unwrap();
        let fixture_tun = root.path().join("tun");
        std::fs::write(&fixture_tun, b"").unwrap();
        assert!(tun_usable(&fixture_tun).is_ok());
        assert!(tun_usable(root.path()).is_err());
    }
}
