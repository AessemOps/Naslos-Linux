//! The VM records and the desired-state renderer (FR-VMT).
//!
//! The API is the brain (the shares pattern): it validates every record,
//! persists `vms.json` on the state PVC, renders the whole desired config and
//! pushes it to vmd, which reconciles QEMU processes against it. The model and
//! validation are shared with vmd via the `naslos-vmd` crate, so both sides
//! enforce exactly the same rules (SEC-1: no unvalidated string ever reaches a
//! QEMU command line).

use naslos_vmd::model::{DesiredConfig, DesiredState, VmSpec};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::sync::Mutex;

/// The events the VM watcher can raise (notifications.rs picks them up by
/// name; the owner enables them on the Notifications page).
pub const EVENT_VM_FAILED: &str = "vm_failed";
pub const EVENT_VM_EXITED: &str = "vm_exited_unexpected";

/// A VM record merged with its live state, as served by `/api/virt/vms`.
#[derive(Debug, Clone, Serialize)]
pub struct VmView {
    #[serde(flatten)]
    pub spec: VmSpec,
    /// Live fields (never persisted): "running", "stopped" or "unknown"
    /// (vmd unreachable).
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(rename = "cpuPercent", skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<f64>,
    #[serde(rename = "memUsedMiB", skip_serializing_if = "Option::is_none")]
    pub mem_used_mib: Option<u32>,
    // The console credentials (vncPort + the per-boot VNC password) never
    // appear in list or detail payloads: only the /api/ws/vm/{name}/vnc
    // preflight returns them, and the page fetches it on demand.
    #[serde(rename = "unexpectedExit", skip_serializing_if = "std::ops::Not::not")]
    pub unexpected_exit: bool,
    #[serde(rename = "lastError", skip_serializing_if = "String::is_empty")]
    pub last_error: String,
}

/// The VM records, persisted to `VMS_CONFIG` (vms.json on the state PVC).
pub struct Store {
    path: String,
    inner: Mutex<Vec<VmSpec>>,
    /// Whether the persisted VM list was read and validated successfully. A
    /// missing or empty file is a valid empty store (fresh install); an
    /// unreadable or invalid file fails closed so the next write cannot
    /// overwrite the only copy with an empty list.
    loaded: std::sync::atomic::AtomicBool,
    /// Why the store failed to load, with recovery guidance. Present exactly
    /// when `loaded` is false.
    load_error: Mutex<Option<String>>,
}

impl Store {
    pub fn new(path: &str) -> Self {
        let store = Self {
            path: path.to_string(),
            inner: Mutex::new(Vec::new()),
            // An empty path is an in-memory test store, not a failed load.
            loaded: std::sync::atomic::AtomicBool::new(path.is_empty()),
            load_error: Mutex::new(None),
        };
        if !path.is_empty() {
            if let Err(e) = store.load() {
                tracing::warn!("could not load the VM records: {e}");
            }
        }
        store
    }

    pub fn from_env() -> Self {
        Self::new(
            &std::env::var("VMS_CONFIG").unwrap_or_else(|_| "/var/lib/naslos/vms.json".to_string()),
        )
    }

    /// Whether the persisted VM list was read successfully.
    pub fn loaded(&self) -> bool {
        self.loaded.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn load_error(&self) -> Option<String> {
        self.load_error.lock().unwrap().clone()
    }

    /// Fail closed unless the persisted store was read successfully.
    pub fn require_loaded(&self) -> Result<(), String> {
        if self.loaded() {
            Ok(())
        } else {
            Err(self
                .load_error()
                .unwrap_or_else(|| format!("VM store {} is unavailable", self.path)))
        }
    }

    fn load(&self) -> Result<(), String> {
        self.loaded
            .store(false, std::sync::atomic::Ordering::SeqCst);
        *self.load_error.lock().unwrap() = None;
        if self.path.is_empty() || !std::path::Path::new(&self.path).exists() {
            self.loaded.store(true, std::sync::atomic::Ordering::SeqCst);
            return Ok(());
        }
        let data = match std::fs::read(&self.path) {
            Ok(data) => data,
            Err(e) => {
                let message = format!(
                    "VM store {} could not be read: {e}; refusing to overwrite it",
                    self.path
                );
                *self.load_error.lock().unwrap() = Some(message.clone());
                return Err(message);
            }
        };
        let list: Vec<VmSpec> = match serde_json::from_slice(&data) {
            Ok(list) => list,
            Err(e) => {
                let backup = match crate::shares::backup_corrupt_store(&self.path, &data) {
                    Ok(path) => format!(" (backup saved to {})", path.display()),
                    Err(backup_err) => format!(" ({backup_err})"),
                };
                let message = format!(
                    "VM store {} is corrupt: {e}{backup}; repair it or replace it with a valid store before changing VMs",
                    self.path
                );
                *self.load_error.lock().unwrap() = Some(message.clone());
                return Err(message);
            }
        };
        // Never trust the on-disk file: re-validate everything
        // (SEC-2026-B12 pattern). Build the candidate first so a bad record
        // cannot leave a partial list behind.
        let mut candidate = Vec::with_capacity(list.len());
        for spec in list {
            if let Err(e) = naslos_vmd::model::validate_vm(&spec) {
                let message = format!(
                    "VM store {} contains an invalid record ({:?}): {e}; repair it or replace it with a valid store before changing VMs",
                    self.path, spec.name
                );
                *self.load_error.lock().unwrap() = Some(message.clone());
                return Err(message);
            }
            candidate.push(spec);
        }
        *self.inner.lock().unwrap() = candidate;
        self.loaded.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    fn save_locked(&self, inner: &[VmSpec]) -> Result<(), String> {
        self.require_loaded()?;
        if self.path.is_empty() {
            return Ok(());
        }
        let json = serde_json::to_vec_pretty(inner).map_err(|e| e.to_string())?;
        crate::chartsrepo::write_atomic(&self.path, &json, 0o600, 0o750)
    }

    pub fn list(&self) -> Vec<VmSpec> {
        self.inner.lock().unwrap().clone()
    }

    pub fn get(&self, name: &str) -> Option<VmSpec> {
        self.inner
            .lock()
            .unwrap()
            .iter()
            .find(|vm| vm.name == name)
            .cloned()
    }

    /// Insert a new record (validated, unique). The in-memory list changes
    /// only after the new file is durable (R-049a-vm): a failed write must
    /// not leave a record the API believes in but the next restart forgets.
    pub fn create(&self, spec: VmSpec) -> Result<VmSpec, String> {
        naslos_vmd::model::validate_vm(&spec)?;
        {
            let mut inner = self.inner.lock().unwrap();
            if inner.iter().any(|vm| vm.name == spec.name) {
                return Err(format!("a VM named {:?} already exists", spec.name));
            }
            // A brand-new VM starts in the desired state its create form
            // chose; the field is validated like everything else.
            let mut next = inner.clone();
            next.push(spec.clone());
            self.save_locked(&next)?;
            *inner = next;
        }
        Ok(spec)
    }

    /// Replace one record's definition (the name is immutable). Persist the
    /// complete new list first, then publish it in memory.
    pub fn update(&self, name: &str, spec: VmSpec) -> Result<VmSpec, String> {
        if spec.name != name {
            return Err("the VM name cannot be changed".to_string());
        }
        naslos_vmd::model::validate_vm(&spec)?;
        let mut inner = self.inner.lock().unwrap();
        let mut next = inner.clone();
        let Some(existing) = next.iter_mut().find(|vm| vm.name == name) else {
            return Err(format!("VM {name:?} does not exist"));
        };
        *existing = spec.clone();
        self.save_locked(&next)?;
        *inner = next;
        Ok(spec)
    }

    /// Remove one record (without touching the dataset; the caller does that).
    pub fn remove(&self, name: &str) -> Result<VmSpec, String> {
        let mut inner = self.inner.lock().unwrap();
        let mut next = inner.clone();
        let index = next
            .iter()
            .position(|vm| vm.name == name)
            .ok_or_else(|| format!("VM {name:?} does not exist"))?;
        let removed = next.remove(index);
        self.save_locked(&next)?;
        *inner = next;
        Ok(removed)
    }

    /// Reject a spec whose NAT host ports collide with another VM's (a
    /// whole-config push fails on vmd for exactly this; catching it here
    /// keeps `vms.json` free of configs that would poison every later push).
    pub fn validate_cross_vm_ports(&self, name: &str, spec: &VmSpec) -> Result<(), String> {
        let inner = self.inner.lock().unwrap();
        for other in inner.iter() {
            if other.name == name {
                continue;
            }
            for fwd in &spec.net.forwards {
                if other.net.forwards.iter().any(|f| f.host == fwd.host) {
                    return Err(format!(
                        "host port {} is already forwarded by VM {:?}",
                        fwd.host, other.name
                    ));
                }
            }
        }
        Ok(())
    }

    /// Set one VM's desired runtime state (start/stop actions). Durable
    /// before the in-memory record changes, same as the CRUD path.
    pub fn set_desired(&self, name: &str, desired: DesiredState) -> Result<(), String> {
        let mut inner = self.inner.lock().unwrap();
        let mut next = inner.clone();
        let Some(vm) = next.iter_mut().find(|vm| vm.name == name) else {
            return Err(format!("VM {name:?} does not exist"));
        };
        vm.desired = desired;
        self.save_locked(&next)?;
        *inner = next;
        Ok(())
    }

    /// Render the desired config to push. `boot` marks autostart VMs as
    /// desired-running (the API startup push: pod restart = VM restart for
    /// autostart-marked VMs, per docs/virtual-machines.md). A plain push
    /// keeps each record's persisted desired state.
    pub fn render_config(&self, boot: bool) -> DesiredConfig {
        let mut vms = self.list();
        if boot {
            for vm in &mut vms {
                if vm.autostart {
                    vm.desired = DesiredState::Running;
                }
            }
        }
        let revision = config_revision(&vms);
        DesiredConfig { revision, vms }
    }
}

/// The revision gates the push: a canonical hash of the config the API is
/// about to hand over, so a stale or interleaved push is detectable.
fn config_revision(vms: &[VmSpec]) -> String {
    let canonical = serde_json::to_vec(vms).unwrap_or_default();
    let digest = Sha256::digest(&canonical);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Merge the records with vmd's live report. `live` is `None` when vmd is
/// unreachable: the records still list, with state "unknown".
pub fn merge_views(records: &[VmSpec], live: Option<&[crate::vmd::VmLive]>) -> Vec<VmView> {
    let mut views = Vec::new();
    for spec in records {
        let entry = live.and_then(|list| list.iter().find(|l| l.name == spec.name));
        let mut view = VmView {
            spec: spec.clone(),
            state: "unknown".into(),
            pid: None,
            cpu_percent: None,
            mem_used_mib: None,
            unexpected_exit: false,
            last_error: String::new(),
        };
        if let Some(l) = entry {
            view.state = l.state.clone();
            if l.state == "running" {
                view.pid = l.pid;
                view.cpu_percent = Some(l.cpu_percent);
                view.mem_used_mib = Some(l.mem_used_mib);
            }
            view.unexpected_exit = l.unexpected_exit;
            view.last_error = l.last_error.clone();
        }
        views.push(view);
    }
    views
}

/// The dataset of one VM under its pool: `<pool>/vms/<name>`.
pub fn vm_dataset(pool: &str, name: &str) -> String {
    format!("{pool}/vms/{name}")
}

/// The image library dataset of one pool: `<pool>/vms/isos`.
pub fn isos_dataset(pool: &str) -> String {
    format!("{pool}/vms/isos")
}

#[cfg(test)]
mod tests {
    use super::*;
    use naslos_vmd::model::{
        CloudInitSpec, DiskBus, DiskFormat, DiskSpec, Firmware, NetMode, NetSpec, PortForward,
    };

    fn spec(name: &str) -> VmSpec {
        VmSpec {
            name: name.into(),
            cpu: 2,
            mem_mib: 2048,
            autostart: false,
            firmware: Firmware::Uefi,
            secure_boot: false,
            tpm: false,
            desired: DesiredState::Stopped,
            disk: DiskSpec {
                size_gb: 40,
                format: DiskFormat::Qcow2,
                bus: DiskBus::Virtio,
                source_image: None,
            },
            net: NetSpec {
                forwards: vec![PortForward {
                    host: 8081,
                    dst: 80,
                }],
                ..NetSpec::default()
            },
            cloud_init: Some(CloudInitSpec {
                hostname: name.into(),
                user: "admin".into(),
                ssh_keys: vec!["ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIExample t@e".into()],
            }),
            iso: Some("isos/debian-13-netinst.iso".into()),
            pool: "tank".into(),
        }
    }

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vms.json");
        let store = Store::new(&path.display().to_string());
        (dir, store)
    }

    #[test]
    fn secure_boot_round_trips_and_legacy_records_default_off() {
        let (dir, store) = store();
        let mut secure = spec("secure");
        secure.secure_boot = true;
        store.create(secure).unwrap();
        assert!(store.get("secure").unwrap().secure_boot);

        // A record written before the field existed must load as off.
        let mut legacy = serde_json::to_value(spec("legacy")).unwrap();
        legacy.as_object_mut().unwrap().remove("secureBoot");
        let path = dir.path().join("legacy.json");
        std::fs::write(&path, serde_json::to_vec(&vec![legacy]).unwrap()).unwrap();
        let legacy_store = Store::new(&path.display().to_string());
        let loaded = legacy_store.get("legacy").expect("legacy record loads");
        assert!(!loaded.secure_boot);
        assert!(!loaded.tpm);
        assert_eq!(loaded.net.mode, NetMode::Nat);
        assert!(loaded.net.nic.is_none());
    }

    #[test]
    fn lan_nic_round_trips_and_switching_to_nat_clears_it() {
        let (_dir, store) = store();
        let mut lan = spec("lan-vm");
        lan.net.mode = NetMode::Lan;
        lan.net.forwards.clear();
        lan.net.nic = Some("br0".into());
        store.create(lan).unwrap();
        assert_eq!(store.get("lan-vm").unwrap().net.nic.as_deref(), Some("br0"));
        assert_eq!(
            store.render_config(false).vms[0].net.nic.as_deref(),
            Some("br0")
        );

        // A NAT edit replaces the whole record, so the stored bridge is gone.
        let mut nat = spec("lan-vm");
        nat.net.mode = NetMode::Nat;
        nat.net.nic = None;
        store.update("lan-vm", nat).unwrap();
        let stored = store.get("lan-vm").unwrap();
        assert_eq!(stored.net.mode, NetMode::Nat);
        assert!(stored.net.nic.is_none());
        assert!(!serde_json::to_string(&store.render_config(false))
            .unwrap()
            .contains("\"nic\""));
    }

    #[test]
    fn tpm_round_trips_through_the_store() {
        let (_dir, store) = store();
        let mut tpm = spec("tpm-vm");
        tpm.tpm = true;
        store.create(tpm).unwrap();
        assert!(store.get("tpm-vm").unwrap().tpm);
        let rendered = store.render_config(false);
        let pushed = rendered.vms.iter().find(|v| v.name == "tpm-vm").unwrap();
        assert!(pushed.tpm);
    }

    #[test]
    fn the_store_round_trips_and_revalidates() {
        let (_dir, store) = store();
        store.create(spec("alpha")).unwrap();
        store.create(spec("beta")).unwrap();
        assert!(store.create(spec("alpha")).is_err());
        assert_eq!(store.list().len(), 2);

        // A name that would not validate never lands in the file.
        let mut bad = spec("UPPER");
        assert!(store.create(bad.clone()).is_err());
        bad.name = "gamma".into();
        assert!(store.create(bad).is_ok());
    }

    #[test]
    fn updates_keep_the_name_immutable() {
        let (_dir, store) = store();
        store.create(spec("alpha")).unwrap();
        let mut renamed = spec("renamed");
        assert!(store.update("alpha", renamed.clone()).is_err());
        renamed.name = "alpha".into();
        renamed.cpu = 4;
        let updated = store.update("alpha", renamed).unwrap();
        assert_eq!(updated.cpu, 4);
        assert_eq!(store.get("alpha").unwrap().cpu, 4);
    }

    #[test]
    fn boot_render_marks_autostart_vms_running() {
        let (_dir, store) = store();
        let mut auto = spec("auto");
        auto.autostart = true;
        store.create(auto).unwrap();
        store.create(spec("manual")).unwrap();

        let plain = store.render_config(false);
        assert_eq!(
            plain.vms.iter().find(|v| v.name == "auto").unwrap().desired,
            DesiredState::Stopped
        );
        let boot = store.render_config(true);
        assert_eq!(
            boot.vms.iter().find(|v| v.name == "auto").unwrap().desired,
            DesiredState::Running
        );
        assert_eq!(
            boot.vms
                .iter()
                .find(|v| v.name == "manual")
                .unwrap()
                .desired,
            DesiredState::Stopped
        );
    }

    #[test]
    fn revisions_change_with_the_config() {
        let (_dir, store) = store();
        store.create(spec("alpha")).unwrap();
        let first = store.render_config(false);
        let unchanged = store.render_config(false);
        assert_eq!(first.revision, unchanged.revision);
        let mut edited = spec("alpha");
        edited.cpu = 8;
        store.update("alpha", edited).unwrap();
        assert_ne!(first.revision, store.render_config(false).revision);
    }

    #[test]
    fn views_merge_live_state_and_survive_a_dead_vmd() {
        let records = vec![spec("alpha")];
        let views = merge_views(&records, None);
        assert_eq!(views[0].state, "unknown");

        let live = vec![crate::vmd::VmLive {
            name: "alpha".into(),
            state: "running".into(),
            pid: Some(42),
            vnc_port: Some(5901),
            vnc_password: "pw123456".into(),
            cpu_percent: 12.5,
            mem_used_mib: 1024,
            ..Default::default()
        }];
        let views = merge_views(&records, Some(&live));
        assert_eq!(views[0].state, "running");
        assert_eq!(views[0].cpu_percent, Some(12.5));
        // The console credentials stay out of list/detail payloads; the
        // serialized view must not carry them at all.
        let encoded = serde_json::to_string(&views[0]).unwrap();
        assert!(!encoded.contains("vncPassword"));
        assert!(!encoded.contains("vncPort"));
    }

    #[test]
    fn dataset_names_are_scoped_under_the_pool() {
        assert_eq!(vm_dataset("tank", "alpha"), "tank/vms/alpha");
        assert_eq!(isos_dataset("tank"), "tank/vms/isos");
    }

    #[test]
    fn cross_vm_port_conflicts_are_caught_before_persisting() {
        let (_dir, store) = store();
        store.create(spec("alpha")).unwrap();
        let mut beta = spec("beta");
        beta.net.forwards = vec![PortForward {
            host: 8082,
            dst: 80,
        }];
        assert!(store.validate_cross_vm_ports("beta", &beta).is_ok());
        beta.net.forwards = spec("alpha").net.forwards.clone();
        let err = store.validate_cross_vm_ports("beta", &beta).unwrap_err();
        assert!(err.contains("8081"), "{err}");
        assert!(err.contains("alpha"), "{err}");
        // Editing alpha itself may keep its own ports.
        assert!(store
            .validate_cross_vm_ports("alpha", &spec("alpha"))
            .is_ok());
    }

    #[test]
    fn a_corrupt_store_is_backed_up_and_mutations_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vms.json");
        std::fs::write(&path, "{not json").unwrap();
        let store = Store::new(&path.display().to_string());
        assert!(!store.loaded());
        let err = store.require_loaded().unwrap_err();
        assert!(err.contains("corrupt"), "{err}");
        assert!(err.contains(".corrupt-"), "{err}");

        assert!(store.create(spec("alpha")).is_err());
        assert!(store.update("alpha", spec("alpha")).is_err());
        assert!(store.remove("alpha").is_err());
        assert!(store.set_desired("alpha", DesiredState::Running).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{not json");
        assert!(store.list().is_empty());

        let backups = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains(".corrupt-"))
            .count();
        assert_eq!(backups, 1, "one corrupt backup");
    }

    #[test]
    fn an_invalid_record_fails_the_whole_store_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vms.json");
        let mut bad = serde_json::to_value(spec("bad")).unwrap();
        bad["name"] = serde_json::json!("UPPER");
        std::fs::write(&path, serde_json::to_vec(&vec![bad]).unwrap()).unwrap();

        let store = Store::new(&path.display().to_string());
        assert!(!store.loaded());
        let err = store.require_loaded().unwrap_err();
        assert!(err.contains("invalid record"), "{err}");
        assert!(store.list().is_empty(), "no partial load");
        assert!(store.create(spec("alpha")).is_err());
    }

    #[test]
    fn a_failed_save_never_publishes_the_in_memory_record() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("not-a-directory");
        std::fs::write(&blocker, b"x").unwrap();
        let store = Store::new(&blocker.join("vms.json").display().to_string());

        assert!(store.create(spec("alpha")).is_err());
        assert!(store.list().is_empty(), "memory changed before the save");

        let mut running = spec("alpha");
        running.desired = DesiredState::Running;
        assert!(store.update("alpha", running.clone()).is_err());
        assert!(store.set_desired("alpha", DesiredState::Running).is_err());
        assert!(store.remove("alpha").is_err());
        assert!(store.list().is_empty());
    }
}
