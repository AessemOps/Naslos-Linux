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
//! The first Buddy receive setting is seeded only when the file does not exist
//! yet, so a node that enabled receive through Helm keeps it after the upgrade.
//! A web upgrade seeds from the *current* release's `helm get values` before the
//! new pack's values are applied ([`seed_from_helm_if_missing`]); a fresh
//! install seeds from the chart-rendered `NASLOS_BUDDY_SEED_*` values. Once the
//! file exists the Helm values are ignored forever.
//!
//! The seed records the host mountpoint, not an inferred dataset name. The
//! startup reconciler resolves the dataset name from the agent's mountpoint
//! listing ([`dataset_for_mountpoint`]), so a dataset with a custom
//! `zfs set mountpoint` is not turned into a non-existent name.

use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// The only schema version this code writes.
pub const SCHEMA_VERSION: u32 = 2;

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
    /// Scheduled SMART self-tests (FR-DHK-07), additive in schema v2.
    #[serde(default, rename = "smartSelfTests")]
    pub smart_selftests: SmartSelfTestSettings,
}

/// Scheduled SMART self-test settings (schema v2).
///
/// `short` runs weekly and `long` monthly by default, both editable from the
/// UI. `run_at` is the UTC `HH:MM` both cadences anchor to (a short test does
/// not start while a long one is due today). `skip_standby` leaves a parked
/// disk asleep rather than spinning it up for a test.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SmartSelfTestSettings {
    /// Master switch for the scheduler. Run-test-now is independent of it.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Weekly short-test day and time (`Mon 02:00`, UTC).
    #[serde(default = "default_short_run_at")]
    pub short_run_at: String,
    /// Monthly long-test day-of-month and time (`1 03:00`, UTC).
    #[serde(default = "default_long_run_at")]
    pub long_run_at: String,
    /// Skip a disk that is in standby instead of waking it (FR-DHK-07).
    #[serde(default = "default_true")]
    pub skip_standby: bool,
    /// Do not start a self-test while any pool runs a scrub or resilver.
    #[serde(default = "default_true")]
    pub skip_during_scrub: bool,
}

fn default_true() -> bool {
    true
}

fn default_short_run_at() -> String {
    "Sun 02:00".to_string()
}

fn default_long_run_at() -> String {
    "1 03:00".to_string()
}

impl Default for SmartSelfTestSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            short_run_at: default_short_run_at(),
            long_run_at: default_long_run_at(),
            skip_standby: true,
            skip_during_scrub: true,
        }
    }
}

impl SmartSelfTestSettings {
    /// Normalize and validate a save. The `runAt` values must parse; a bad
    /// value is refused rather than silently replaced.
    pub fn normalize(&self) -> Result<Self, String> {
        let mut next = self.clone();
        next.short_run_at = next
            .short_run_at
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        next.long_run_at = next
            .long_run_at
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        crate::smart_selftest_schedule::parse_weekly(&next.short_run_at)?;
        crate::smart_selftest_schedule::parse_monthly(&next.long_run_at)?;
        Ok(next)
    }
}

/// Buddy Backup receive-side settings.
///
/// `receiveDataset` is the declarative value the operator picks. The two paths
/// are server-resolved, not user input: `receiveHostPath` is the dataset's
/// mountpoint as reported by the agent, and `receivePath` is the same mount
/// mapped into the API container through the fixed pools mount. Storing both
/// lets the startup reconciler revalidate the same dataset without the UI, but
/// the live receiver is only published after that validation.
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

/// The secret-free projection included in the config export (`FR-CFG-07`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Export {
    pub buddy: ExportBuddy,
    #[serde(default, rename = "smartSelfTests")]
    pub smart_selftests: ExportSmartSelfTests,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExportBuddy {
    pub receive_enabled: bool,
    pub receive_dataset: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExportSmartSelfTests {
    pub enabled: bool,
    pub short_run_at: String,
    pub long_run_at: String,
    pub skip_standby: bool,
    pub skip_during_scrub: bool,
}

impl NodeSettings {
    pub fn export(&self) -> Export {
        Export {
            buddy: ExportBuddy {
                receive_enabled: self.buddy.receive_enabled,
                receive_dataset: self.buddy.receive_dataset.clone(),
            },
            smart_selftests: ExportSmartSelfTests {
                enabled: self.smart_selftests.enabled,
                short_run_at: self.smart_selftests.short_run_at.clone(),
                long_run_at: self.smart_selftests.long_run_at.clone(),
                skip_standby: self.smart_selftests.skip_standby,
                skip_during_scrub: self.smart_selftests.skip_during_scrub,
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

    /// Build the initial document. The seed carries the legacy *mountpoint*, not
    /// a guessed dataset name: the startup reconciler resolves the name through
    /// the agent (`dataset_for_mountpoint`). A seed that points outside the
    /// fixed pool root is refused (receive disabled) rather than risking a
    /// write to an unrelated path.
    pub fn document(&self, host_root: &str, mount_root: &str) -> NodeSettings {
        let host_path = self.receive_host_path.trim().to_string();
        let mut buddy = BuddySettings {
            receive_enabled: self.enabled && !host_path.is_empty(),
            receive_host_path: host_path,
            ..Default::default()
        };
        if !buddy.receive_host_path.is_empty() {
            match map_rooted(&buddy.receive_host_path, host_root, mount_root) {
                Some(path) => buddy.receive_path = path,
                None => {
                    tracing::warn!(
                        "the seeded Buddy receive path {} is outside the pools root {}; Buddy receive is disabled until the dataset is chosen again",
                        buddy.receive_host_path,
                        host_root
                    );
                    buddy.receive_enabled = false;
                    buddy.receive_path.clear();
                }
            }
        }
        NodeSettings {
            version: SCHEMA_VERSION,
            buddy,
            smart_selftests: SmartSelfTestSettings::default(),
        }
    }
}

/// Persist the one-time seed from a web upgrade.
///
/// The web upgrader runs before the new release is installed, so it has the
/// *current* release's `helm get values` document. The new pack's
/// `values-installer.yaml` ships `buddy.enabled: false`, and the override
/// rebuild drops every `buddy.*` key, so seeding from the post-upgrade render
/// would silently lose a Helm-enabled receiver. This writes `node-settings.json`
/// only when it does not exist yet; after that the file is authoritative.
pub fn seed_from_helm_if_missing(path: &str, values: &serde_json::Value) -> Result<bool, String> {
    if path.is_empty() || Path::new(path).exists() {
        return Ok(false);
    }
    let buddy = values.get("buddy");
    let enabled = buddy
        .and_then(|value| value.get("enabled"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let receive_host_path = buddy
        .and_then(|value| value.get("receiveHostPath"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    let host_root = buddy
        .and_then(|value| value.get("poolsHostPath"))
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(DEFAULT_POOL_HOST_ROOT);
    let mount_root = buddy
        .and_then(|value| value.get("poolsMountPath"))
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(DEFAULT_MOUNT_ROOT);
    let document = Seed {
        enabled,
        receive_host_path,
    }
    .document(
        host_root.trim_end_matches('/'),
        mount_root.trim_end_matches('/'),
    );
    let mut bytes =
        serde_json::to_vec_pretty(&document).map_err(|e| format!("encoding node settings: {e}"))?;
    bytes.push(b'\n');
    crate::chartsrepo::write_atomic(path, &bytes, 0o600, 0o750)?;
    tracing::info!("seeded node settings at {path} from the current release's Buddy values");
    Ok(true)
}

/// Resolve the ZFS dataset name whose host mountpoint is `mountpoint`.
///
/// The seed and a hand-written document can only carry a mountpoint; the agent
/// is the source of truth for the name. A dataset with a custom
/// `zfs set mountpoint` therefore still resolves correctly.
pub fn dataset_for_mountpoint(
    datasets: &[crate::agent::Dataset],
    mountpoint: &str,
) -> Option<String> {
    let target = mountpoint.trim_end_matches('/');
    if target.is_empty() {
        return None;
    }
    datasets
        .iter()
        .find(|dataset| {
            !dataset.name.is_empty() && dataset.mountpoint.trim_end_matches('/') == target
        })
        .map(|dataset| dataset.name.clone())
}

/// A settings store backed by one versioned JSON file. An empty path is an
/// in-memory store for tests and for installs without a state volume.
pub struct Store {
    path: String,
    host_root: String,
    mount_root: String,
    inner: Mutex<NodeSettings>,
    /// Incremented on every successful Buddy write. The startup reconciler
    /// compares it so a retry cannot re-apply a snapshot an admin has replaced
    /// (or re-enable receive after a disable).
    generation: AtomicU64,
    loaded: AtomicBool,
    load_error: Mutex<Option<String>>,
}

/// Why [`Store::update_buddy_if`] refused a write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateError {
    /// The caller's snapshot is older than the current settings.
    Stale,
    /// The store could not persist the new value.
    Failed(String),
}

impl std::fmt::Display for UpdateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UpdateError::Stale => write!(f, "node settings changed while the request was running"),
            UpdateError::Failed(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for UpdateError {}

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
            generation: AtomicU64::new(0),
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

    /// The current write generation, for compare-and-set writers.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// Replace the Buddy section. The write is atomic and happens before the
    /// in-memory value is swapped, so a failed write never makes memory ahead
    /// of disk.
    pub fn update_buddy(&self, buddy: BuddySettings) -> Result<(), String> {
        self.update_buddy_if(None, buddy)
            .map_err(|error| error.to_string())
    }

    /// Replace the Buddy section only when no writer has changed it since
    /// `expected_generation` (or unconditionally when it is `None`).
    ///
    /// One lock covers normalize, persist and publish, so concurrent writers
    /// cannot leave disk and memory disagreeing. A stale generation is refused
    /// before anything is written, which lets the startup reconciler stop rather
    /// than re-enable a setting an admin just disabled.
    pub fn update_buddy_if(
        &self,
        expected_generation: Option<u64>,
        mut buddy: BuddySettings,
    ) -> Result<(), UpdateError> {
        self.require_loaded().map_err(UpdateError::Failed)?;
        normalize(&mut buddy, &self.host_root, &self.mount_root);
        let mut current = self.inner.lock().unwrap();
        if let Some(expected) = expected_generation {
            if self.generation() != expected {
                return Err(UpdateError::Stale);
            }
        }
        let mut candidate = current.clone();
        candidate.version = SCHEMA_VERSION;
        candidate.buddy = buddy;
        self.save_locked(&candidate).map_err(UpdateError::Failed)?;
        *current = candidate;
        self.generation.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    pub fn smart_selftests(&self) -> SmartSelfTestSettings {
        self.inner.lock().unwrap().smart_selftests.clone()
    }

    /// Replace the SMART self-test section. Validation runs before anything is
    /// written, so a bad `runAt` never reaches the file. This deliberately does
    /// NOT bump `generation`: that counter is Buddy's compare-and-set token, and
    /// changing it would abort the startup Buddy reconcile (`reconcile_startup`)
    /// for an unrelated schedule save.
    pub fn update_smart_selftests(&self, settings: SmartSelfTestSettings) -> Result<(), String> {
        self.require_loaded()?;
        let settings = settings.normalize()?;
        let mut current = self.inner.lock().unwrap();
        let mut candidate = current.clone();
        candidate.version = SCHEMA_VERSION;
        candidate.smart_selftests = settings;
        self.save_locked(&candidate)?;
        *current = candidate;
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
        // read. The original bytes are copied aside first: a version-less
        // document that already carried a `buddy` object is valid v1 shape, and
        // must never be silently replaced without a backup.
        let migrated = data_matches(&data, &settings);
        if !migrated {
            let backup = match backup_before_rewrite(&self.path, &data) {
                Ok(path) => path,
                Err(e) => {
                    let message = format!(
                        "node settings {} are valid but could not be backed up before migration: {e}; refusing to rewrite them",
                        self.path
                    );
                    *self.load_error.lock().unwrap() = Some(message.clone());
                    return Err(message);
                }
            };
            tracing::info!(
                "backed up {} to {} before migrating it",
                self.path,
                backup.display()
            );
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

/// Fill the server-resolved path and refuse an unrooted or unsourced value.
///
/// The dataset name is never inferred from the mountpoint here: the agent's
/// listing is the source of truth, and a mountpoint can be custom. A seed that
/// has only a host mountpoint therefore stays enabled with an empty
/// `receiveDataset` until the startup reconciler resolves it.
fn normalize(buddy: &mut BuddySettings, host_root: &str, mount_root: &str) {
    buddy.receive_dataset = buddy.receive_dataset.trim().to_string();
    buddy.receive_host_path = buddy.receive_host_path.trim().to_string();
    buddy.receive_path = buddy.receive_path.trim().to_string();

    if buddy.receive_host_path.is_empty() {
        // With no agent-reported mountpoint there is no proven write root.
        buddy.receive_enabled = false;
        buddy.receive_path.clear();
        return;
    }
    if let Some(path) = map_rooted(&buddy.receive_host_path, host_root, mount_root) {
        buddy.receive_path = path;
    } else {
        // The persisted path is not under the fixed root: keep the values for
        // display but never let the receiver write there.
        buddy.receive_enabled = false;
        buddy.receive_path.clear();
    }
    if buddy.receive_path.is_empty() {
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
    // A missing `version` is a legacy document. If it already carries a `buddy`
    // object it is v1 shape (for example a hand-repaired file), not the flat v0
    // shape: keep it and let `load` back it up before rewriting it.
    let has_buddy = value.get("buddy").is_some();
    let migrated = match version {
        0 if has_buddy => value,
        0 => migrate_v0(value),
        // v1 is v2 minus the SMART self-test section; serde's default fills it.
        1 | 2 => value,
        other => return Err(format!("unsupported schema version {other}")),
    };
    let mut settings: NodeSettings =
        serde_json::from_value(migrated).map_err(|e| format!("invalid document: {e}"))?;
    // A section that arrived from a v1 (or hand-repaired) document is filled
    // with the current defaults; a bad stored `runAt` is normalized when it
    // parses and otherwise left for the scheduler to refuse, rather than
    // failing the whole load.
    if let Ok(normalized) = settings.smart_selftests.normalize() {
        settings.smart_selftests = normalized;
    }
    settings.version = SCHEMA_VERSION;
    Ok(settings)
}

/// Copy a document aside before a migration rewrite. The suffix is deliberately
/// distinct from `.corrupt-*`: the original is valid, just older.
fn backup_before_rewrite(path: &str, data: &[u8]) -> Result<PathBuf, String> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    for attempt in 0..100u32 {
        let suffix = if attempt == 0 {
            format!(".pre-migrate-{stamp}")
        } else {
            format!(".pre-migrate-{stamp}-{attempt}")
        };
        let backup = PathBuf::from(format!("{path}{suffix}"));
        if backup.exists() {
            continue;
        }
        std::fs::write(&backup, data).map_err(|e| format!("saving {}: {e}", backup.display()))?;
        let _ =
            std::fs::set_permissions(&backup, std::os::unix::fs::PermissionsExt::from_mode(0o600));
        return Ok(backup);
    }
    Err("could not find a free filename for the migration backup".to_string())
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
    fn a_legacy_document_is_migrated_backed_up_and_rewritten() {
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
        assert_eq!(buddy.receive_dataset, "", "the legacy name is not guessed");
        assert_eq!(buddy.receive_host_path, "/var/mnt/tank/naslos-buddy");
        assert_eq!(buddy.receive_path, "/pools/tank/naslos-buddy");
        let rewritten: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(rewritten["version"], SCHEMA_VERSION);
        assert_eq!(rewritten["buddy"]["receiveDataset"], "");
        let backups = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains("pre-migrate"))
            .count();
        assert_eq!(backups, 1, "a migrated document must be copied aside");
    }

    #[test]
    fn a_v1_document_gains_the_smart_selftest_section_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-settings.json");
        // A v1 document (no smartSelfTests) must load with the defaults and be
        // migrated to v2 with a backup.
        std::fs::write(
            &path,
            br#"{"version": 1, "buddy": {"receiveEnabled": false, "receiveDataset": "", "receiveHostPath": "", "receivePath": ""}}"#,
        )
        .unwrap();
        let store = open_store(&dir);
        assert!(store.loaded());
        let smart = store.smart_selftests();
        assert!(smart.enabled);
        assert!(smart.skip_standby);
        assert_eq!(smart.short_run_at, "Sun 02:00");
        assert_eq!(smart.long_run_at, "1 03:00");
        let rewritten: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(rewritten["version"], SCHEMA_VERSION);
        assert_eq!(rewritten["smartSelfTests"]["shortRunAt"], "Sun 02:00");
        let backups = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains("pre-migrate"))
            .count();
        assert_eq!(backups, 1, "a migrated v1 document must be copied aside");
    }

    #[test]
    fn updating_smart_selftests_refuses_a_bad_run_at() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        let before = store.smart_selftests();
        let bad = SmartSelfTestSettings {
            short_run_at: "Funday 02:00".into(),
            ..before.clone()
        };
        assert!(store.update_smart_selftests(bad).is_err());
        assert_eq!(
            store.smart_selftests(),
            before,
            "a refused save changes nothing"
        );

        let good = SmartSelfTestSettings {
            enabled: false,
            short_run_at: "Mon 04:30".into(),
            long_run_at: "15 05:00".into(),
            skip_standby: false,
            skip_during_scrub: false,
        };
        store.update_smart_selftests(good.clone()).unwrap();
        assert_eq!(store.smart_selftests(), good);
        // The exported projection carries the same values.
        let export = store.get().export();
        assert_eq!(export.smart_selftests.short_run_at, "Mon 04:30");
        assert!(!export.smart_selftests.skip_standby);
    }

    #[test]
    fn a_versionless_current_shape_is_kept_and_backed_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-settings.json");
        let original = br#"{"buddy": {"receiveEnabled": true, "receiveDataset": "tank/naslos-buddy", "receiveHostPath": "/var/mnt/tank/naslos-buddy", "receivePath": "/pools/tank/naslos-buddy"}}"#;
        std::fs::write(&path, original).unwrap();
        let store = open_store(&dir);
        assert!(store.loaded());
        let buddy = store.buddy();
        assert!(
            buddy.receive_enabled,
            "a version-less v1 shape must not be reset"
        );
        assert_eq!(buddy.receive_dataset, "tank/naslos-buddy");
        let backups: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains("pre-migrate"))
            .map(|entry| entry.path())
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(std::fs::read(&backups[0]).unwrap(), original);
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
    fn a_seed_keeps_the_mountpoint_for_agent_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let seeded = Seed {
            enabled: true,
            receive_host_path: "/var/mnt/ssd-storage/naslos-buddy".into(),
        }
        .document("/var/mnt", "/pools");
        assert!(seeded.buddy.receive_enabled);
        assert_eq!(seeded.buddy.receive_dataset, "");
        assert_eq!(seeded.buddy.receive_path, "/pools/ssd-storage/naslos-buddy");

        let path = dir.path().join("node-settings.json");
        std::fs::write(&path, serde_json::to_vec(&seeded).unwrap()).unwrap();
        let store = open_store(&dir);
        let buddy = store.buddy();
        assert!(buddy.receive_enabled);
        assert_eq!(buddy.receive_host_path, "/var/mnt/ssd-storage/naslos-buddy");

        let datasets = vec![crate::agent::Dataset {
            name: "ssd-storage/custom-name".into(),
            mountpoint: "/var/mnt/ssd-storage/naslos-buddy".into(),
            mounted: true,
            ..Default::default()
        }];
        assert_eq!(
            dataset_for_mountpoint(&datasets, &buddy.receive_host_path).as_deref(),
            Some("ssd-storage/custom-name")
        );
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
    fn a_web_upgrade_seeds_a_helm_enabled_receive_before_the_new_values_apply() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-settings.json");
        // The current release (before the upgrade) still has receive enabled.
        let current = serde_json::json!({
            "domain": "naslos.local",
            "buddy": {
                "enabled": true,
                "receiveHostPath": "/var/mnt/ssd-storage/naslos-buddy",
                "poolsHostPath": "/var/mnt",
                "poolsMountPath": "/pools",
            },
        });
        // The override rebuild deliberately drops buddy.*, so the new pack
        // renders values-installer.yaml (Buddy off). Seeding must happen from
        // the current release before the upgrade, not from that render.
        let overrides = crate::upgrade::overrides::rebuild(&current).unwrap();
        assert!(overrides.get("buddy").is_none());

        assert!(seed_from_helm_if_missing(path.to_str().unwrap(), &current).unwrap());
        let store = open_store(&dir);
        let buddy = store.buddy();
        assert!(
            buddy.receive_enabled,
            "a web upgrade lost a Helm-enabled Buddy receive"
        );
        assert_eq!(buddy.receive_host_path, "/var/mnt/ssd-storage/naslos-buddy");
        assert_eq!(buddy.receive_path, "/pools/ssd-storage/naslos-buddy");
        assert_eq!(buddy.receive_dataset, "", "the agent resolves the name");

        // The file is authoritative afterwards: a second render (Buddy off)
        // must not touch it.
        let later = serde_json::json!({
            "buddy": {"enabled": false, "receiveHostPath": ""},
        });
        assert!(!seed_from_helm_if_missing(path.to_str().unwrap(), &later).unwrap());
        assert!(open_store(&dir).buddy().receive_enabled);
    }

    #[test]
    fn a_smart_selftest_save_does_not_bump_the_buddy_generation() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        let before = store.generation();
        store
            .update_smart_selftests(SmartSelfTestSettings {
                enabled: false,
                short_run_at: "Mon 04:30".into(),
                long_run_at: "15 05:00".into(),
                skip_standby: false,
                skip_during_scrub: true,
            })
            .unwrap();
        assert_eq!(
            store.generation(),
            before,
            "a SMART save must not invalidate the Buddy reconcile token"
        );
        assert_eq!(store.smart_selftests().short_run_at, "Mon 04:30");
    }

    #[test]
    fn a_stale_generation_cannot_re_enable_after_a_disable() {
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
        let snapshot = store.generation();
        store
            .update_buddy(BuddySettings {
                receive_enabled: false,
                receive_dataset: "tank/naslos-buddy".into(),
                receive_host_path: "/var/mnt/tank/naslos-buddy".into(),
                receive_path: "/pools/tank/naslos-buddy".into(),
            })
            .unwrap();
        let stale = store.update_buddy_if(
            Some(snapshot),
            BuddySettings {
                receive_enabled: true,
                receive_dataset: "tank/naslos-buddy".into(),
                receive_host_path: "/var/mnt/tank/naslos-buddy".into(),
                receive_path: "/pools/tank/naslos-buddy".into(),
            },
        );
        assert_eq!(stale, Err(UpdateError::Stale));
        assert!(
            !store.buddy().receive_enabled,
            "a stale reconciler re-enabled a disabled receiver"
        );
    }

    #[test]
    fn concurrent_writers_keep_disk_and_memory_in_sync() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-settings.json");
        let store = std::sync::Arc::new(open_store(&dir));
        let mut handles = Vec::new();
        for index in 0..8u32 {
            let store = store.clone();
            handles.push(std::thread::spawn(move || {
                store
                    .update_buddy(BuddySettings {
                        receive_enabled: index % 2 == 0,
                        receive_dataset: format!("tank/dataset-{index}"),
                        receive_host_path: format!("/var/mnt/tank/dataset-{index}"),
                        receive_path: format!("/pools/tank/dataset-{index}"),
                    })
                    .unwrap();
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let from_disk: NodeSettings =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(from_disk.buddy, store.buddy());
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
