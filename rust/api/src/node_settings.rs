//! API-owned node settings (D1).
//!
//! Node configuration that must survive a web upgrade lives here instead of in
//! Helm values. The installer contract deliberately keeps rebuilding only the
//! eight keys in [`crate::upgrade::overrides::KEYS`]; everything else comes from
//! the new pack, so a toggle stored in Helm is reset by the next upgrade. This
//! store is the API-owned home for those toggles; the chart always renders the
//! capability and this file decides whether it is on.
//!
//! The document is versioned, written atomically (temp file + fsync + rename +
//! parent-directory fsync, via [`crate::chartsrepo::write_atomic`]) and
//! migrated on load. A future schema bump adds a migration arm rather than
//! guessing at the old shape. A corrupt or newer-than-supported document fails
//! closed: reads keep working, writes are refused so a bad file is never
//! silently overwritten.
//!
//! The first Buddy receive setting is seeded from the chart-rendered legacy
//! values (`NASLOS_BUDDY_SEED_*`) only when the file does not exist yet, so a
//! node that enabled receive through Helm keeps it after the upgrade. Once the
//! file exists the Helm values are ignored forever.

use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

/// The only schema version this code writes.
pub const SCHEMA_VERSION: u32 = 1;

const DEFAULT_FILE: &str = "/var/lib/naslos/node-settings.json";
const DEFAULT_POOL_HOST_ROOT: &str = "/var/mnt";
const DEFAULT_MOUNT_ROOT: &str = "/pools";

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NodeSettings {
    /// `0` accepts a pre-versioned legacy document (migrated on load).
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub buddy: BuddySettings,
}

/// Buddy Backup receive-side settings.
///
/// `receiveDataset` is the declarative value the operator picks. The two paths
/// are server-resolved, not user input: `receiveHostPath` is the dataset's
/// mountpoint as reported by the agent, and `receivePath` is the same mount
/// mapped into the API container through the fixed pools mount. Storing both
/// lets the API rebuild the receiver at startup without an agent call (the
/// startup reconciler revalidates asynchronously).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BuddySettings {
    #[serde(default)]
    pub receive_enabled: bool,
    #[serde(default)]
    pub receive_dataset: String,
    #[serde(default)]
    pub receive_host_path: String,
    #[serde(default)]
    pub receive_path: String,
}

impl BuddySettings {
    /// The container path a configured receiver should use, if any.
    pub fn active_path(&self) -> Option<&str> {
        if self.receive_enabled && !self.receive_path.trim().is_empty() {
            Some(self.receive_path.as_str())
        } else {
            None
        }
    }
}

/// The secret-free projection included in the config export (`FR-CFG-07`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Export {
    pub buddy: ExportBuddy,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExportBuddy {
    pub receive_enabled: bool,
    pub receive_dataset: String,
}

impl NodeSettings {
    pub fn export(&self) -> Export {
        Export {
            buddy: ExportBuddy {
                receive_enabled: self.buddy.receive_enabled,
                receive_dataset: self.buddy.receive_dataset.clone(),
            },
        }
    }
}

/// The one-time migration seed the chart renders from the legacy Helm values.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Seed {
    pub enabled: bool,
    pub receive_host_path: String,
}

impl Seed {
    pub fn from_env() -> Self {
        Self {
            enabled: std::env::var("NASLOS_BUDDY_SEED_ENABLED")
                .map(|v| v == "true" || v == "1")
                .unwrap_or(false),
            receive_host_path: std::env::var("NASLOS_BUDDY_SEED_RECEIVE_HOST_PATH")
                .unwrap_or_default(),
        }
    }

    /// Build the initial document. A seed that points outside the fixed pool
    /// root is refused (receive disabled) rather than risking a write to an
    /// unrelated path.
    pub fn document(&self, host_root: &str, mount_root: &str) -> NodeSettings {
        let mut buddy = BuddySettings {
            receive_enabled: self.enabled && !self.receive_host_path.trim().is_empty(),
            receive_host_path: self.receive_host_path.trim().to_string(),
            ..Default::default()
        };
        if !buddy.receive_host_path.is_empty() {
            match relative_to_root(&buddy.receive_host_path, host_root) {
                Some(relative) => {
                    buddy.receive_dataset = relative;
                    if let Some(path) = map_rooted(&buddy.receive_host_path, host_root, mount_root)
                    {
                        buddy.receive_path = path;
                    } else {
                        buddy.receive_enabled = false;
                    }
                }
                None => {
                    tracing::warn!(
                        "the seeded Buddy receive path {} is outside the pools root {}; Buddy receive is disabled until the dataset is chosen again",
                        buddy.receive_host_path,
                        host_root
                    );
                    buddy.receive_enabled = false;
                }
            }
        }
        NodeSettings {
            version: SCHEMA_VERSION,
            buddy,
        }
    }
}

/// A settings store backed by one versioned JSON file. An empty path is an
/// in-memory store for tests and for installs without a state volume.
pub struct Store {
    path: String,
    host_root: String,
    mount_root: String,
    inner: Mutex<NodeSettings>,
    loaded: AtomicBool,
    load_error: Mutex<Option<String>>,
}

impl Store {
    pub fn new(path: &str) -> Self {
        Self::with_roots(path, DEFAULT_POOL_HOST_ROOT, DEFAULT_MOUNT_ROOT)
    }

    pub fn with_roots(path: &str, host_root: &str, mount_root: &str) -> Self {
        let store = Self {
            path: path.to_string(),
            host_root: host_root.trim_end_matches('/').to_string(),
            mount_root: mount_root.trim_end_matches('/').to_string(),
            inner: Mutex::new(NodeSettings {
                version: SCHEMA_VERSION,
                ..Default::default()
            }),
            loaded: AtomicBool::new(path.is_empty()),
            load_error: Mutex::new(None),
        };
        if !path.is_empty() {
            if let Err(e) = store.load() {
                tracing::warn!("could not load node settings: {e}");
            }
        }
        store
    }

    pub fn from_env() -> Self {
        Self::with_roots(
            &std::env::var("NODE_SETTINGS_PATH").unwrap_or_else(|_| DEFAULT_FILE.to_string()),
            &std::env::var("NASLOS_BUDDY_POOL_HOST_ROOT")
                .unwrap_or_else(|_| DEFAULT_POOL_HOST_ROOT.to_string()),
            &std::env::var("NASLOS_BUDDY_MOUNT_ROOT")
                .unwrap_or_else(|_| DEFAULT_MOUNT_ROOT.to_string()),
        )
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn host_root(&self) -> &str {
        &self.host_root
    }

    pub fn mount_root(&self) -> &str {
        &self.mount_root
    }

    /// Whether the persisted document was read (or seeded) successfully.
    pub fn loaded(&self) -> bool {
        self.loaded.load(Ordering::SeqCst)
    }

    pub fn load_error(&self) -> Option<String> {
        self.load_error.lock().unwrap().clone()
    }

    /// Fail closed unless the document loaded: writing would overwrite an
    /// unreadable or newer file.
    pub fn require_loaded(&self) -> Result<(), String> {
        if self.loaded() {
            Ok(())
        } else {
            Err(self
                .load_error()
                .unwrap_or_else(|| format!("node settings {} are unavailable", self.path)))
        }
    }

    pub fn get(&self) -> NodeSettings {
        self.inner.lock().unwrap().clone()
    }

    pub fn buddy(&self) -> BuddySettings {
        self.inner.lock().unwrap().buddy.clone()
    }

    /// Replace the Buddy section. The write is atomic and happens before the
    /// in-memory value is swapped, so a failed write never makes memory ahead
    /// of disk.
    pub fn update_buddy(&self, mut buddy: BuddySettings) -> Result<(), String> {
        self.require_loaded()?;
        normalize(&mut buddy, &self.host_root, &self.mount_root);
        let mut candidate = self.inner.lock().unwrap().clone();
        candidate.version = SCHEMA_VERSION;
        candidate.buddy = buddy;
        self.save_locked(&candidate)?;
        *self.inner.lock().unwrap() = candidate;
        Ok(())
    }

    fn load(&self) -> Result<(), String> {
        self.loaded.store(false, Ordering::SeqCst);
        *self.load_error.lock().unwrap() = None;
        let exists = Path::new(&self.path).exists();
        if !exists {
            let seeded = Seed::from_env().document(&self.host_root, &self.mount_root);
            // Persist the seed so the next start does not re-read Helm values.
            // A failed write is not fatal for this process: keep the seeded
            // value in memory and try again next start.
            if let Err(e) = self.save_locked(&seeded) {
                tracing::warn!("could not persist the seeded node settings: {e}");
            }
            *self.inner.lock().unwrap() = seeded;
            self.loaded.store(true, Ordering::SeqCst);
            return Ok(());
        }
        let data = match std::fs::read(&self.path) {
            Ok(data) => data,
            Err(e) => {
                let message = format!(
                    "node settings {} could not be read: {e}; refusing to overwrite them",
                    self.path
                );
                *self.load_error.lock().unwrap() = Some(message.clone());
                return Err(message);
            }
        };
        let mut settings = match parse_document(&data) {
            Ok(settings) => settings,
            Err(e) => {
                let backup = match crate::shares::backup_corrupt_store(&self.path, &data) {
                    Ok(path) => format!(" (backup saved to {})", path.display()),
                    Err(backup_err) => format!(" ({backup_err})"),
                };
                let message = format!(
                    "node settings {} are invalid: {e}{backup}; repair or replace the file before changing node settings",
                    self.path
                );
                *self.load_error.lock().unwrap() = Some(message.clone());
                return Err(message);
            }
        };
        normalize(&mut settings.buddy, &self.host_root, &self.mount_root);
        settings.version = SCHEMA_VERSION;
        // A migrated document is written back so the next start is a straight
        // read; a failed write keeps the migrated value in memory.
        let migrated = data_matches(&data, &settings);
        if !migrated {
            if let Err(e) = self.save_locked(&settings) {
                tracing::warn!("could not persist the migrated node settings: {e}");
            }
        }
        *self.inner.lock().unwrap() = settings;
        self.loaded.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn save_locked(&self, settings: &NodeSettings) -> Result<(), String> {
        if self.path.is_empty() {
            return Ok(());
        }
        let mut bytes = serde_json::to_vec_pretty(settings)
            .map_err(|e| format!("encoding node settings: {e}"))?;
        bytes.push(b'\n');
        crate::chartsrepo::write_atomic(&self.path, &bytes, 0o600, 0o750)
    }

    /// The persisted host mount for the registry's overlap guard.
    pub fn receive_host_path(&self) -> String {
        self.inner.lock().unwrap().buddy.receive_host_path.clone()
    }
}

/// Fill the server-resolved fields and refuse an unrooted path.
fn normalize(buddy: &mut BuddySettings, host_root: &str, mount_root: &str) {
    buddy.receive_dataset = buddy.receive_dataset.trim().to_string();
    buddy.receive_host_path = buddy.receive_host_path.trim().to_string();
    buddy.receive_path = buddy.receive_path.trim().to_string();

    if buddy.receive_host_path.is_empty() && !buddy.receive_dataset.is_empty() {
        buddy.receive_host_path = format!(
            "{}/{}",
            host_root.trim_end_matches('/'),
            buddy.receive_dataset.trim_start_matches('/')
        );
    }
    if buddy.receive_dataset.is_empty() && !buddy.receive_host_path.is_empty() {
        if let Some(relative) = relative_to_root(&buddy.receive_host_path, host_root) {
            buddy.receive_dataset = relative;
        }
    }
    if let Some(path) = map_rooted(&buddy.receive_host_path, host_root, mount_root) {
        buddy.receive_path = path;
    } else if !buddy.receive_host_path.is_empty() {
        // The persisted path is not under the fixed root: keep the values for
        // display but never let the receiver write there.
        buddy.receive_enabled = false;
        buddy.receive_path.clear();
    }
    if buddy.receive_dataset.is_empty() || buddy.receive_path.is_empty() {
        buddy.receive_enabled = false;
    }
}

/// `host_root + "/" + relative` mapped under `mount_root`, rejecting `..`,
/// absolute components and empty segments.
pub fn map_rooted(host_path: &str, host_root: &str, mount_root: &str) -> Option<String> {
    let relative = relative_to_root(host_path, host_root)?;
    let mut out = PathBuf::from(mount_root);
    let relative_path = Path::new(&relative);
    if relative_path.is_absolute() || relative.is_empty() {
        return None;
    }
    for component in relative_path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            _ => return None,
        }
    }
    Some(out.to_string_lossy().into_owned())
}

/// The path relative to `root`, or `None` when it is not a strict child.
pub fn relative_to_root(path: &str, root: &str) -> Option<String> {
    let root = root.trim_end_matches('/');
    let prefix = format!("{root}/");
    let rest = path.trim_end_matches('/').strip_prefix(&prefix)?;
    if rest.is_empty()
        || rest
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return None;
    }
    Some(rest.to_string())
}

fn parse_document(data: &[u8]) -> Result<NodeSettings, String> {
    let value: serde_json::Value =
        serde_json::from_slice(data).map_err(|e| format!("not valid JSON: {e}"))?;
    let version = value
        .get("version")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0) as u32;
    if version > SCHEMA_VERSION {
        return Err(format!(
            "schema version {version} is newer than this API supports ({SCHEMA_VERSION})"
        ));
    }
    let migrated = match version {
        0 => migrate_v0(value),
        1 => value,
        other => return Err(format!("unsupported schema version {other}")),
    };
    let mut settings: NodeSettings =
        serde_json::from_value(migrated).map_err(|e| format!("invalid document: {e}"))?;
    settings.version = SCHEMA_VERSION;
    Ok(settings)
}

/// v0 was a flat pre-versioned document (`buddyEnabled`/`buddyReceiveHostPath`)
/// used by the earliest migration builds.
fn migrate_v0(value: serde_json::Value) -> serde_json::Value {
    let enabled = value
        .get("buddyEnabled")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let host_path = value
        .get("buddyReceiveHostPath")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    serde_json::json!({
        "version": SCHEMA_VERSION,
        "buddy": {
            "receiveEnabled": enabled,
            "receiveDataset": "",
            "receiveHostPath": host_path,
            "receivePath": "",
        }
    })
}

fn data_matches(data: &[u8], settings: &NodeSettings) -> bool {
    serde_json::from_slice::<NodeSettings>(data)
        .map(|parsed| &parsed == settings)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn open_store(dir: &tempfile::TempDir) -> Store {
        Store::with_roots(
            dir.path().join("node-settings.json").to_str().unwrap(),
            "/var/mnt",
            "/pools",
        )
    }

    fn temp_files(dir: &tempfile::TempDir) -> Vec<PathBuf> {
        std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(".tmp-"))
            })
            .collect()
    }

    #[test]
    fn a_missing_file_is_an_empty_disabled_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        assert!(store.loaded());
        assert!(!store.buddy().receive_enabled);
        assert_eq!(store.get().version, SCHEMA_VERSION);
        assert!(temp_files(&dir).is_empty());
    }

    #[test]
    fn a_legacy_document_is_migrated_and_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-settings.json");
        std::fs::write(
            &path,
            br#"{"buddyEnabled": true, "buddyReceiveHostPath": "/var/mnt/tank/naslos-buddy"}"#,
        )
        .unwrap();
        let store = open_store(&dir);
        assert!(store.loaded());
        let buddy = store.buddy();
        assert!(buddy.receive_enabled);
        assert_eq!(buddy.receive_dataset, "tank/naslos-buddy");
        assert_eq!(buddy.receive_host_path, "/var/mnt/tank/naslos-buddy");
        assert_eq!(buddy.receive_path, "/pools/tank/naslos-buddy");
        let rewritten: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(rewritten["version"], SCHEMA_VERSION);
        assert_eq!(rewritten["buddy"]["receiveDataset"], "tank/naslos-buddy");
    }

    #[test]
    fn a_newer_document_fails_closed_and_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-settings.json");
        let original = br#"{"version": 99, "buddy": {"receiveEnabled": true}}"#;
        std::fs::write(&path, original).unwrap();
        let store = open_store(&dir);
        assert!(!store.loaded());
        assert!(store.require_loaded().is_err());
        assert!(store
            .update_buddy(BuddySettings {
                receive_enabled: false,
                ..Default::default()
            })
            .is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }

    #[test]
    fn a_corrupt_document_fails_closed_and_is_backed_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-settings.json");
        std::fs::write(&path, b"{not json").unwrap();
        let store = open_store(&dir);
        assert!(!store.loaded());
        assert!(store
            .update_buddy(BuddySettings {
                receive_enabled: true,
                receive_dataset: "tank/x".into(),
                receive_host_path: "/var/mnt/tank/x".into(),
                receive_path: "/pools/tank/x".into(),
            })
            .is_err());
        let backups = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains("corrupt"))
            .count();
        assert_eq!(backups, 1, "a corrupt store must be copied aside");
    }

    #[test]
    fn update_is_atomic_and_leaves_no_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        store
            .update_buddy(BuddySettings {
                receive_enabled: true,
                receive_dataset: "tank/naslos-buddy".into(),
                receive_host_path: "/var/mnt/tank/naslos-buddy".into(),
                receive_path: "/pools/tank/naslos-buddy".into(),
            })
            .unwrap();
        assert!(store.buddy().receive_enabled);
        assert!(temp_files(&dir).is_empty());
        let raw = std::fs::read(dir.path().join("node-settings.json")).unwrap();
        assert!(serde_json::from_slice::<NodeSettings>(&raw).is_ok());
    }

    #[test]
    fn a_seed_keeps_a_helm_enabled_receive() {
        let dir = tempfile::tempdir().unwrap();
        let seeded = Seed {
            enabled: true,
            receive_host_path: "/var/mnt/ssd-storage/naslos-buddy".into(),
        }
        .document("/var/mnt", "/pools");
        let path = dir.path().join("node-settings.json");
        std::fs::write(&path, serde_json::to_vec(&seeded).unwrap()).unwrap();
        let store = open_store(&dir);
        let buddy = store.buddy();
        assert!(buddy.receive_enabled);
        assert_eq!(buddy.receive_dataset, "ssd-storage/naslos-buddy");
        assert_eq!(buddy.receive_path, "/pools/ssd-storage/naslos-buddy");
    }

    #[test]
    fn a_seed_outside_the_pool_root_is_disabled() {
        let seeded = Seed {
            enabled: true,
            receive_host_path: "/etc/naslos-buddy".into(),
        }
        .document("/var/mnt", "/pools");
        assert!(!seeded.buddy.receive_enabled);
        assert!(seeded.buddy.receive_path.is_empty());
    }

    #[test]
    fn an_installer_upgrade_does_not_reset_a_ui_enabled_receive() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        store
            .update_buddy(BuddySettings {
                receive_enabled: true,
                receive_dataset: "tank/naslos-buddy".into(),
                receive_host_path: "/var/mnt/tank/naslos-buddy".into(),
                receive_path: "/pools/tank/naslos-buddy".into(),
            })
            .unwrap();

        // N+1 renders the installer profile (Buddy off) and rebuilds only the
        // eight installer override keys; the settings file must survive.
        let current = json!({
            "domain": "naslos.local",
            "buddy": {"enabled": false, "receiveHostPath": ""},
        });
        let overrides = crate::upgrade::overrides::rebuild(&current).unwrap();
        assert!(overrides.get("buddy").is_none());
        let reloaded = open_store(&dir);
        assert!(
            reloaded.buddy().receive_enabled,
            "an installer-profile upgrade reset a UI-enabled Buddy receive"
        );
        assert_eq!(reloaded.buddy().receive_dataset, "tank/naslos-buddy");
    }

    #[test]
    fn rooted_mapping_rejects_traversal() {
        assert_eq!(
            map_rooted("/var/mnt/tank/x", "/var/mnt", "/pools").as_deref(),
            Some("/pools/tank/x")
        );
        assert!(map_rooted("/var/mnt/../etc", "/var/mnt", "/pools").is_none());
        assert!(map_rooted("/etc/passwd", "/var/mnt", "/pools").is_none());
        assert!(map_rooted("/var/mnt", "/var/mnt", "/pools").is_none());
        assert!(relative_to_root("/var/mntx/y", "/var/mnt").is_none());
    }
}
