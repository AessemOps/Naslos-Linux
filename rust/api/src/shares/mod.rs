//! SMB/NFS share management (port of `api/internal/shares`).
//!
//! The API owns the share definitions and renders `smb.conf`/`ganesha.conf`; the
//! privileged agent writes them onto the Talos host. The renderers interpolate
//! share fields verbatim, so `validate_share_fields` is what stops a field from
//! injecting a new config directive (NAS-007).

pub mod acl;
pub mod render;
pub mod smbusers;

use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// A share protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    #[default]
    Smb,
    Nfs,
    Afp,
}

impl Protocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Protocol::Smb => "smb",
            Protocol::Nfs => "nfs",
            Protocol::Afp => "afp",
        }
    }
}

/// A single share definition (field-for-field with the Go `Share`).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Share {
    pub name: String,
    pub path: String,
    #[serde(default)]
    pub protocol: Protocol,
    #[serde(default)]
    pub description: String,
    #[serde(default, rename = "readOnly")]
    pub read_only: bool,
    #[serde(default)]
    pub browseable: bool,
    #[serde(default, rename = "allowedHosts")]
    pub allowed_hosts: Vec<String>,
    #[serde(default, rename = "validUsers")]
    pub valid_users: Vec<String>,
    #[serde(default, rename = "validGroups")]
    pub valid_groups: Vec<String>,
    #[serde(default, rename = "timeMachine")]
    pub time_machine: bool,
    #[serde(default, rename = "noRootSquash")]
    pub no_root_squash: bool,
    #[serde(default, rename = "shadowCopies")]
    pub shadow_copies: bool,
    #[serde(default)]
    pub audit: bool,
    /// Require SMB3 transport encryption (`smb encrypt = required`) on this share.
    #[serde(default, rename = "encryptRequired")]
    pub encrypt_required: bool,
    /// Enable the Samba `vfs_recycle` trash folder (`.recycle/%U`) on this share.
    #[serde(default, rename = "recycleBin")]
    pub recycle_bin: bool,
    #[serde(default, rename = "createdAt")]
    pub created_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub enabled: bool,
    /// Transient reconcile state: the share's path is on a locked encrypted
    /// dataset, so it is skipped from the rendered Samba/NFS config rather than
    /// serving an empty mountpoint (FR-ENC-09). Recomputed from the agent's
    /// dataset list on every apply and never written to the share store; the
    /// stored definition is unchanged, so unlocking the dataset brings the
    /// share back. Included in API responses so the UI can show the status.
    #[serde(default, skip_serializing_if = "is_false")]
    pub locked: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// `POST /api/shares` request.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct CreateShareRequest {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub protocol: Protocol,
    #[serde(default)]
    pub description: String,
    #[serde(default, rename = "readOnly")]
    pub read_only: bool,
    #[serde(default)]
    pub browseable: Option<bool>,
    #[serde(default, rename = "allowedHosts")]
    pub allowed_hosts: Vec<String>,
    #[serde(default, rename = "validUsers")]
    pub valid_users: Vec<String>,
    #[serde(default, rename = "validGroups")]
    pub valid_groups: Vec<String>,
    #[serde(default, rename = "timeMachine")]
    pub time_machine: bool,
    #[serde(default, rename = "noRootSquash")]
    pub no_root_squash: bool,
    #[serde(default, rename = "shadowCopies")]
    pub shadow_copies: bool,
    #[serde(default)]
    pub audit: bool,
    #[serde(default, rename = "encryptRequired")]
    pub encrypt_required: bool,
    #[serde(default, rename = "recycleBin")]
    pub recycle_bin: bool,
    #[serde(default)]
    pub enabled: Option<bool>,
}

/// `PUT /api/shares/{name}` request. Option fields: present means change.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct UpdateShareRequest {
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default, rename = "readOnly")]
    pub read_only: Option<bool>,
    #[serde(default)]
    pub browseable: Option<bool>,
    #[serde(default, rename = "allowedHosts")]
    pub allowed_hosts: Option<Vec<String>>,
    #[serde(default, rename = "validUsers")]
    pub valid_users: Option<Vec<String>>,
    #[serde(default, rename = "validGroups")]
    pub valid_groups: Option<Vec<String>>,
    #[serde(default, rename = "timeMachine")]
    pub time_machine: Option<bool>,
    #[serde(default, rename = "noRootSquash")]
    pub no_root_squash: Option<bool>,
    #[serde(default, rename = "shadowCopies")]
    pub shadow_copies: Option<bool>,
    #[serde(default)]
    pub audit: Option<bool>,
    #[serde(default, rename = "encryptRequired")]
    pub encrypt_required: Option<bool>,
    #[serde(default, rename = "recycleBin")]
    pub recycle_bin: Option<bool>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

/// The rendered service configuration for the current share state.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ConfigBundle {
    #[serde(rename = "sambaConf")]
    pub samba_conf: String,
    #[serde(rename = "ganeshaConf")]
    pub ganesha_conf: String,
    #[serde(default, rename = "sambaUsers")]
    pub samba_users: String,
    #[serde(default, rename = "nssPasswd")]
    pub nss_passwd: String,
    #[serde(default, rename = "nssGroup")]
    pub nss_group: String,
    #[serde(default, rename = "nssShadow")]
    pub nss_shadow: String,
    pub revision: String,
    #[serde(rename = "shareCount")]
    pub share_count: i32,
}

/// Manages share definitions.
pub struct Manager {
    shares: HashMap<String, Share>,
    config_path: String,
    zfs_base: String,
    /// Whether the persisted share list was read successfully. A missing,
    /// empty or empty-array file is a valid empty store (fresh install) and
    /// loads; only an existing unparsable file fails closed. A failed store
    /// must not be rendered and pushed as "no shares" over a working node
    /// configuration.
    loaded: bool,
    /// Why the store failed to load, with recovery guidance. Present exactly
    /// when `loaded` is false.
    load_error: Option<String>,
    /// Monotonic counter folded into each rendered revision, so two applies
    /// rendered in the same millisecond still order deterministically.
    apply_seq: u64,
    /// The mountpoints of the encrypted datasets seen across successful dataset
    /// reads. Encryption is a create-time property, so a path that was ever
    /// under an encrypted dataset cannot have become plain; this is the
    /// fail-closed basis for a withdrawal when a later read fails. The set is
    /// *unioned* with each new read rather than replaced, so a read that omits
    /// a dataset (an unimported pool, a dataset created since the last listing)
    /// cannot erase the basis. An entry is pruned only when a successful read
    /// shows the dataset still exists and is unencrypted, or the dataset is
    /// gone from the read and no share references it.
    /// `None` means no successful read has ever happened (cold start), so every
    /// share's lock state is unknown.
    encrypted_mountpoints: Option<Vec<String>>,
    /// Set when a locked flag changed but the node has not yet acknowledged a
    /// push with the new config. The periodic tick retries until it clears.
    needs_apply: bool,
    /// The fingerprint of the last config the node acknowledged, and the status
    /// it returned. A failed read withdraws shares and re-renders the same
    /// fail-closed config every tick; this lets that path skip an unchanged
    /// re-push (FR-ENC-09).
    last_applied_fingerprint: Option<String>,
    last_applied_status: Option<crate::agent::SharesConfigStatus>,
}

/// Save a copy of an unparsable store before refusing to touch it.
///
/// The original file is left in place: the operator must repair or remove it
/// explicitly, so a restart can never silently replace it with an empty store.
/// An existing backup is never overwritten.
pub(crate) fn backup_corrupt_store(path: &str, data: &[u8]) -> Result<PathBuf, String> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    for attempt in 0..100u32 {
        let suffix = if attempt == 0 {
            format!(".corrupt-{stamp}")
        } else {
            format!(".corrupt-{stamp}-{attempt}")
        };
        let backup = PathBuf::from(format!("{path}{suffix}"));
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&backup)
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "saving corrupt-store backup {}: {e}",
                    backup.display()
                ))
            }
        };
        use std::io::Write;
        if let Err(e) = file.write_all(data).and_then(|_| file.sync_all()) {
            let _ = std::fs::remove_file(&backup);
            return Err(format!(
                "saving corrupt-store backup {}: {e}",
                backup.display()
            ));
        }
        return Ok(backup);
    }
    Err("could not find a free filename for the corrupt-store backup".to_string())
}

/// The directory tree shares may live under (overridable for development).
pub fn default_zfs_base() -> String {
    std::env::var("SHARES_ZFS_BASE").unwrap_or_else(|_| "/var/mnt".to_string())
}

/// The default share config path (overridable by `SHARES_CONFIG`).
pub fn default_config_path() -> String {
    std::env::var("SHARES_CONFIG").unwrap_or_else(|_| "/var/lib/naslos/shares.json".to_string())
}

impl Manager {
    pub fn new(config_path: &str, zfs_base: &str) -> Self {
        let base = if zfs_base.is_empty() {
            default_zfs_base()
        } else {
            zfs_base.to_string()
        };
        let mut m = Self {
            shares: HashMap::new(),
            config_path: config_path.to_string(),
            zfs_base: base,
            loaded: false,
            load_error: None,
            apply_seq: 0,
            encrypted_mountpoints: None,
            needs_apply: false,
            last_applied_fingerprint: None,
            last_applied_status: None,
        };
        m.load();
        m
    }

    pub fn from_env() -> Self {
        Self::new(&default_config_path(), &default_zfs_base())
    }

    pub fn zfs_base(&self) -> &str {
        &self.zfs_base
    }

    /// Whether the persisted share list was read successfully.
    pub fn loaded(&self) -> bool {
        self.loaded
    }

    /// Fail closed unless the persisted store was read successfully.
    ///
    /// Every mutation and every apply must call this first: writing a fresh
    /// list over an unreadable file would discard the only copy of the shares.
    pub fn require_loaded(&self) -> Result<(), String> {
        if self.loaded {
            Ok(())
        } else {
            Err(self
                .load_error
                .clone()
                .unwrap_or_else(|| format!("share store {} is unavailable", self.config_path)))
        }
    }

    fn load(&mut self) {
        self.loaded = false;
        self.load_error = None;
        if self.config_path.is_empty() {
            self.loaded = true;
            return;
        }
        let data = match std::fs::read(&self.config_path) {
            Ok(data) => data,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Fresh install: no store yet. Start empty and create the
                // file on the first save; this must not block share creation.
                self.loaded = true;
                return;
            }
            Err(e) => {
                self.load_error = Some(format!(
                    "share store {} could not be read: {e}; refusing to overwrite it",
                    self.config_path
                ));
                return;
            }
        };
        if data.iter().all(|b| b.is_ascii_whitespace()) {
            // An empty file (for example a freshly provisioned volume) is a
            // valid empty store, not a corruption.
            self.loaded = true;
            return;
        }
        let list = match serde_json::from_slice::<Vec<Share>>(&data) {
            Ok(list) => list,
            Err(e) => {
                let backup = match backup_corrupt_store(&self.config_path, &data) {
                    Ok(path) => format!(" (backup saved to {})", path.display()),
                    Err(backup_err) => format!(" ({backup_err})"),
                };
                self.load_error = Some(format!(
                    "share store {} is corrupt: {e}{backup}; repair it or replace it with a valid store before changing shares",
                    self.config_path
                ));
                return;
            }
        };
        self.loaded = true;
        for mut s in list {
            if s.name.is_empty() {
                continue;
            }
            s.allowed_hosts = normalize_list(&s.allowed_hosts);
            s.valid_users = normalize_list(&s.valid_users);
            s.valid_groups = normalize_list(&s.valid_groups);
            if validate_share_fields(&s).is_err() {
                continue;
            }
            self.shares.insert(s.name.clone(), s);
        }
    }

    /// Persist a candidate share map without touching in-memory state.
    ///
    /// Mutations write the new map first and only swap it into `self.shares`
    /// after the rename succeeded, so a failed save leaves memory and disk in
    /// agreement (R-049b-shares).
    fn write_snapshot(&self, shares: &HashMap<String, Share>) -> Result<(), String> {
        self.require_loaded()?;
        if self.config_path.is_empty() {
            return Ok(());
        }
        // `locked` is transient reconcile state (recomputed from the agent on
        // every apply), so it must never be persisted: a restart would
        // otherwise surface a stale locked share until the next apply. Clear
        // it on the copy being written and leave in-memory state alone.
        let mut list: Vec<Share> = shares.values().cloned().collect();
        for share in &mut list {
            share.locked = false;
        }
        list.sort_by(|a, b| a.name.cmp(&b.name));
        let mut data =
            serde_json::to_vec_pretty(&list).map_err(|e| format!("marshaling shares: {e}"))?;
        data.push(b'\n');

        let path = Path::new(&self.config_path);
        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        if !dir.as_os_str().is_empty() && dir != Path::new(".") {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("creating shares config directory: {e}"))?;
        }
        let tmp = tempfile::Builder::new()
            .prefix(".shares-")
            .suffix(".tmp")
            .tempfile_in(dir)
            .map_err(|e| format!("creating temp shares config: {e}"))?;
        {
            use std::io::Write;
            let mut f = tmp
                .as_file()
                .try_clone()
                .map_err(|e| format!("writing shares config: {e}"))?;
            f.write_all(&data)
                .map_err(|e| format!("writing shares config: {e}"))?;
            f.sync_all()
                .map_err(|e| format!("syncing shares config: {e}"))?;
        }
        let tmp_path = tmp.into_temp_path();
        std::fs::set_permissions(
            &tmp_path,
            std::os::unix::fs::PermissionsExt::from_mode(0o600),
        )
        .map_err(|e| format!("setting shares config mode: {e}"))?;
        std::fs::rename(&tmp_path, &self.config_path)
            .map_err(|e| format!("replacing shares config: {e}"))?;
        Ok(())
    }

    /// All shares, ordered by name.
    pub fn list(&self) -> Vec<Share> {
        let mut out: Vec<Share> = self.shares.values().cloned().collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    pub fn get(&self, name: &str) -> Result<Share, String> {
        self.shares
            .get(name)
            .cloned()
            .ok_or_else(|| format!("share {name:?} not found"))
    }

    /// Recompute the transient `locked` flag for every share from the agent's
    /// dataset list (FR-ENC-09).
    ///
    /// A share whose path is on (or beneath) a locked encrypted dataset is
    /// marked locked and skipped by the renderers, so Samba/NFS never serve an
    /// empty mountpoint. The stored definitions are untouched: a later apply
    /// after the dataset is unlocked clears the flag and the share returns.
    /// Returns the names that are now locked, sorted.
    pub fn apply_locked_state(&mut self, datasets: &[crate::agent::Dataset]) -> Vec<String> {
        let mut locked = Vec::new();
        let mut changed = false;
        for share in self.shares.values_mut() {
            let is_locked =
                crate::dataset_encryption::locked_dataset_for_path(&share.path, datasets).is_some();
            if share.locked != is_locked {
                changed = true;
            }
            share.locked = is_locked;
            if is_locked {
                locked.push(share.name.clone());
            }
        }
        if changed {
            self.needs_apply = true;
        }
        locked.sort();
        locked
    }

    /// Whether any share's `locked` flag would change under `datasets`, or a
    /// previous change is still unacknowledged. The periodic key-state
    /// reconcile uses this to re-apply the shares config on an actual change or
    /// while a failed push is still pending (FR-ENC-09), so a tick with no
    /// lock-state movement and no pending apply does not push a new config.
    pub fn locked_state_differs(&self, datasets: &[crate::agent::Dataset]) -> bool {
        self.needs_apply
            || self.shares.values().any(|share| {
                let is_locked =
                    crate::dataset_encryption::locked_dataset_for_path(&share.path, datasets)
                        .is_some();
                share.locked != is_locked
            })
    }

    /// Record the encrypted dataset mountpoints from a successful read into the
    /// durable fail-closed basis (FR-ENC-09). This does not touch the locked
    /// flags or the pending-apply flag: the caller runs [`apply_locked_state`]
    /// separately.
    ///
    /// The set is unioned, not replaced: encryption is create-time, so a path
    /// that was ever under an encrypted dataset stays in the basis even when a
    /// later read omits that dataset (an unimported pool, a dataset created
    /// since the last listing). An entry is dropped only when the read proves it
    /// can be: the dataset is still there and reports `off`, or it is absent
    /// from the read and no current share references it.
    pub fn record_dataset_snapshot(&mut self, datasets: &[crate::agent::Dataset]) {
        let mut present: HashMap<String, bool> = HashMap::new();
        for dataset in datasets {
            if let Some(mountpoint) = crate::dataset_encryption::dataset_mountpoint(dataset) {
                let mountpoint = clean_path(&mountpoint);
                present.insert(
                    mountpoint,
                    crate::dataset_encryption::dataset_is_encrypted(dataset),
                );
            }
        }

        let share_paths: Vec<String> = self
            .shares
            .values()
            .map(|share| clean_path(&share.path))
            .collect();
        let mut remembered: Vec<String> = self.encrypted_mountpoints.take().unwrap_or_default();
        remembered.retain(|mountpoint| match present.get(mountpoint) {
            Some(is_encrypted) => *is_encrypted,
            None => share_paths
                .iter()
                .any(|path| *path == *mountpoint || path.starts_with(&format!("{mountpoint}/"))),
        });

        for (mountpoint, is_encrypted) in present {
            if is_encrypted && !remembered.contains(&mountpoint) {
                remembered.push(mountpoint);
            }
        }
        remembered.sort();
        remembered.dedup();
        self.encrypted_mountpoints = Some(remembered);
    }

    /// Fail closed when the encryption state cannot be read (FR-ENC-09).
    ///
    /// Marks as `locked` every share whose path is on or beneath a mountpoint
    /// of a known-encrypted dataset from the last successful read, so the
    /// renderers omit it from the pushed Samba/NFS config. Shares on a
    /// known-plain path keep serving: an encrypted dataset is a create-time
    /// property, so a path that was not under one at the last read cannot have
    /// become encrypted since (a new encrypted dataset is a new path).
    ///
    /// When no successful read has ever happened (cold start), every share's
    /// state is unknown, so every share is withdrawn.
    ///
    /// Returns the names that are now locked, sorted.
    pub fn withdraw_on_unknown_lock_state(&mut self) -> Vec<String> {
        let mut locked = Vec::new();
        let mut changed = false;
        match &self.encrypted_mountpoints {
            None => {
                for share in self.shares.values_mut() {
                    if !share.locked {
                        changed = true;
                    }
                    share.locked = true;
                    locked.push(share.name.clone());
                }
            }
            Some(encrypted) => {
                let encrypted: Vec<String> = encrypted.clone();
                for share in self.shares.values_mut() {
                    let clean = clean_path(&share.path);
                    let under_encrypted = encrypted
                        .iter()
                        .any(|mp| clean == *mp || clean.starts_with(&format!("{mp}/")));
                    if under_encrypted {
                        if !share.locked {
                            changed = true;
                        }
                        share.locked = true;
                        locked.push(share.name.clone());
                    }
                }
            }
        }
        if changed {
            self.needs_apply = true;
        }
        locked.sort();
        locked
    }

    /// Whether the in-memory locked flags have not been acknowledged by a
    /// successful push since they last changed. The periodic key-state tick
    /// retries while this is set, so a failed apply is never silent
    /// (FR-ENC-09).
    pub fn needs_apply(&self) -> bool {
        self.needs_apply
    }

    /// Clear the dirty flag after the node acknowledged the rendered config.
    pub fn mark_applied(&mut self) {
        self.needs_apply = false;
    }

    /// Record a config the node acknowledged, so a later fail-closed re-render
    /// that produces the exact same content can skip an unchanged re-push
    /// (FR-ENC-09). Also clears the pending-apply flag.
    pub fn record_applied(
        &mut self,
        fingerprint: String,
        status: crate::agent::SharesConfigStatus,
    ) {
        self.needs_apply = false;
        self.last_applied_fingerprint = Some(fingerprint);
        self.last_applied_status = Some(status);
    }

    /// The status the node returned for the last config it acknowledged, when
    /// that config is content-identical to `fingerprint`. `None` when nothing
    /// was applied yet or the content differs.
    pub fn applied_status_for(
        &self,
        fingerprint: &str,
    ) -> Option<&crate::agent::SharesConfigStatus> {
        if self.needs_apply || self.last_applied_fingerprint.as_deref() != Some(fingerprint) {
            return None;
        }
        self.last_applied_status.as_ref()
    }

    /// Record that the node did not acknowledge a rendered config, whatever the
    /// cause (a failed startup apply, an explicit apply, a mutation, or a
    /// lock-state push). The periodic tick keeps re-applying until a push
    /// succeeds, so a transient agent failure is never silent (FR-ENC-09).
    ///
    /// Unlike [`apply_locked_state`] this does not depend on a locked flag
    /// moving: a startup apply with no lock-state change still has to be
    /// retried when its push fails.
    pub fn mark_push_failed(&mut self) {
        self.needs_apply = true;
    }

    pub fn create(&mut self, req: &CreateShareRequest) -> Result<Share, String> {
        validate_share_name(&req.name)?;
        let clean_path = self.normalize_path(&req.path)?;
        if req.protocol != Protocol::Smb && req.protocol != Protocol::Nfs {
            return Err(format!(
                "unsupported protocol {:?}: supported protocols are {:?} and {:?}",
                req.protocol.as_str(),
                Protocol::Smb.as_str(),
                Protocol::Nfs.as_str()
            ));
        }
        if self.shares.contains_key(&req.name) {
            return Err(format!("share {:?} already exists", req.name));
        }

        let share = Share {
            name: req.name.clone(),
            path: clean_path,
            protocol: req.protocol,
            description: req.description.clone(),
            read_only: req.read_only,
            browseable: req.browseable.unwrap_or(true),
            allowed_hosts: normalize_list(&req.allowed_hosts),
            valid_users: normalize_list(&req.valid_users),
            valid_groups: normalize_list(&req.valid_groups),
            time_machine: req.time_machine,
            no_root_squash: req.no_root_squash,
            shadow_copies: req.shadow_copies,
            audit: req.audit,
            encrypt_required: req.encrypt_required,
            recycle_bin: req.recycle_bin,
            created_at: Some(Utc::now()),
            enabled: req.enabled.unwrap_or(true),
            locked: false,
        };
        validate_share_fields(&share)?;
        let mut next = self.shares.clone();
        next.insert(share.name.clone(), share.clone());
        self.write_snapshot(&next)?;
        self.shares = next;
        Ok(share)
    }

    pub fn update(&mut self, name: &str, req: &UpdateShareRequest) -> Result<Share, String> {
        let mut share = self.get(name)?;

        if let Some(path) = &req.path {
            share.path = self.normalize_path(path)?;
        }
        if let Some(d) = &req.description {
            share.description = d.clone();
        }
        if let Some(v) = req.read_only {
            share.read_only = v;
        }
        if let Some(v) = req.browseable {
            share.browseable = v;
        }
        if let Some(v) = &req.allowed_hosts {
            share.allowed_hosts = normalize_list(v);
        }
        if let Some(v) = &req.valid_users {
            share.valid_users = normalize_list(v);
        }
        if let Some(v) = &req.valid_groups {
            share.valid_groups = normalize_list(v);
        }
        if let Some(v) = req.time_machine {
            share.time_machine = v;
        }
        if let Some(v) = req.no_root_squash {
            share.no_root_squash = v;
        }
        if let Some(v) = req.shadow_copies {
            share.shadow_copies = v;
        }
        if let Some(v) = req.audit {
            share.audit = v;
        }
        if let Some(v) = req.encrypt_required {
            share.encrypt_required = v;
        }
        if let Some(v) = req.recycle_bin {
            share.recycle_bin = v;
        }
        if let Some(v) = req.enabled {
            share.enabled = v;
        }

        validate_share_fields(&share)?;
        let mut next = self.shares.clone();
        next.insert(name.to_string(), share.clone());
        self.write_snapshot(&next)?;
        self.shares = next;
        Ok(share)
    }

    pub fn delete(&mut self, name: &str) -> Result<(), String> {
        self.get(name)?;
        let mut next = self.shares.clone();
        next.remove(name);
        self.write_snapshot(&next)?;
        self.shares = next;
        Ok(())
    }

    /// Put `share` back (used to roll a handler back when the node rejected the
    /// rendered config, AUD-2611-T10-2).
    pub fn restore(&mut self, share: Share) -> Result<(), String> {
        let mut next = self.shares.clone();
        next.insert(share.name.clone(), share);
        self.write_snapshot(&next)?;
        self.shares = next;
        Ok(())
    }

    /// Validate that `path` is inside the ZFS base and is a directory.
    ///
    /// Every component below the base must be a real directory, not a symlink:
    /// the rendered Samba/Ganesha config is resolved by the host-side server, so
    /// a symlink planted inside a writable share would otherwise export its
    /// target (AUD-2611-T5-1 / SEC-2026-B5).
    pub fn validate_path(&self, path: &str) -> Result<(), String> {
        let clean = self.normalize_path(path)?;
        let meta = std::fs::metadata(&clean).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                format!("path does not exist: {clean}")
            } else {
                format!("stat path: {e}")
            }
        })?;
        if !meta.is_dir() {
            return Err(format!("path is not a directory: {clean}"));
        }
        self.reject_symlinks(&clean)
    }

    /// Reject any symlink component between the ZFS base and `clean`.
    ///
    /// `symlink_metadata` inspects the link itself instead of following it, so
    /// this is independent of where the link points and works with the
    /// read-only `/var/mnt` mount the API already has.
    fn reject_symlinks(&self, clean: &str) -> Result<(), String> {
        let base = clean_path(&self.zfs_base);
        let Some(rest) = clean.strip_prefix(&format!("{base}/")) else {
            return Err(format!("share path must be a directory inside {base}"));
        };
        let mut current = std::path::PathBuf::from(&base);
        for part in rest.split('/').filter(|p| !p.is_empty()) {
            current.push(part);
            let meta = std::fs::symlink_metadata(&current)
                .map_err(|e| format!("stat {}: {e}", current.display()))?;
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "share path may not contain a symlink: {}",
                    current.display()
                ));
            }
        }
        Ok(())
    }

    /// Canonicalise a share path and require it strictly inside the ZFS base.
    fn normalize_path(&self, path: &str) -> Result<String, String> {
        if path.trim().is_empty() {
            return Err("share path is required".to_string());
        }
        let clean = clean_path(path);
        let base = clean_path(&self.zfs_base);
        if clean == base || !clean.starts_with(&format!("{base}/")) {
            return Err(format!("share path must be a directory inside {base}"));
        }
        Ok(clean)
    }

    /// The rendered config bundle for the current share state.
    ///
    /// Each call allocates a strictly increasing revision: (epoch millis,
    /// in-process sequence, nonce, content hash). The agent rejects a revision
    /// that is not newer than the one already applied, and the API serialises
    /// applies, so an out-of-order push can never win (R-054).
    pub fn render_config_bundle(&mut self) -> ConfigBundle {
        // A locked share is not served, so it is not counted in the applied
        // share count either (FR-ENC-09).
        let enabled = self
            .shares
            .values()
            .filter(|s| s.enabled && !s.locked)
            .count() as i32;
        self.apply_seq = self.apply_seq.saturating_add(1);
        ConfigBundle {
            samba_conf: self.generate_samba_config(),
            ganesha_conf: self.generate_ganesha_config(),
            revision: self.revision(),
            share_count: enabled,
            ..Default::default()
        }
    }

    /// A monotonic revision plus a content fingerprint of the share set.
    fn revision(&self) -> String {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        format!(
            "{millis:013}-{:010}-{nonce:08x}-{}",
            self.apply_seq,
            self.content_fingerprint()
        )
    }

    /// A stable content hash of the enabled share set.
    fn content_fingerprint(&self) -> String {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        for s in self.list() {
            h.update(
                format!(
                    "{}\u{0}{}\u{0}{}\u{0}{}\u{0}{}\u{0}{}\u{0}{}\u{0}{}\u{0}{}\u{0}{}\u{0}{}\u{0}{}\u{0}{}\u{0}{}\u{0}{}\u{0}{}\n",
                    s.name,
                    s.path,
                    s.protocol.as_str(),
                    s.enabled,
                    s.read_only,
                    s.browseable,
                    s.time_machine,
                    s.no_root_squash,
                    s.shadow_copies,
                    s.audit,
                    s.encrypt_required,
                    s.recycle_bin,
                    s.allowed_hosts.join(","),
                    s.valid_users.join(","),
                    s.valid_groups.join(","),
                    s.description
                )
                .as_bytes(),
            );
        }
        let digest = h.finalize();
        digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
    }
}

/// Whether `path` lives on one of the given dataset mountpoints.
pub fn path_on_dataset(path: &str, mountpoints: &[String]) -> (String, bool) {
    let clean = clean_path(path);
    if !clean.starts_with('/') {
        return (String::new(), false);
    }
    let mut best = String::new();
    for mp in mountpoints {
        let mp = clean_path(mp.trim());
        if mp.is_empty() || mp == "." || mp == "/" || !mp.starts_with('/') {
            continue;
        }
        if (clean == mp || clean.starts_with(&format!("{mp}/"))) && mp.len() > best.len() {
            best = mp;
        }
    }
    let found = !best.is_empty();
    (best, found)
}

/// `filepath.Clean` for absolute/unix paths.
pub fn clean_path(s: &str) -> String {
    if s.is_empty() {
        return ".".to_string();
    }
    let rooted = s.starts_with('/');
    let mut out: Vec<&str> = Vec::new();
    for part in s.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            p => out.push(p),
        }
    }
    let joined = out.join("/");
    if rooted {
        format!("/{joined}")
    } else if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

/// Reject names that are empty, contain separators/control chars, or would be
/// ambiguous as a config section / export key.
pub fn validate_share_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("share name is required".to_string());
    }
    if name.len() > 80 {
        return Err("share name must be 80 characters or fewer".to_string());
    }
    if name.chars().any(|c| {
        matches!(
            c,
            '/' | '\\'
                | '['
                | ']'
                | '"'
                | '\''
                | ':'
                | '*'
                | '?'
                | '<'
                | '>'
                | '='
                | '+'
                | ';'
                | ','
                | '#'
                | '{'
                | '}'
        )
    }) {
        return Err(
            "share name must not contain any of / \\ [ ] \" ' : * ? < > = + ; , # { }".to_string(),
        );
    }
    if name.contains(['\n', '\r', '\0', '\t']) {
        return Err("share name must not contain control characters".to_string());
    }
    if name.trim() != name {
        return Err("share name must not start or end with whitespace".to_string());
    }
    Ok(())
}

/// Reject characters that would start a new directive/statement (NAS-007).
pub fn validate_share_fields(share: &Share) -> Result<(), String> {
    validate_no_control_chars("description", &share.description)?;
    validate_no_control_chars("path", &share.path)?;
    // A trailing backslash continues the directive on the next line, and '#'
    // starts a comment, in both smb.conf and ganesha.conf. Rejecting them here
    // keeps the rendered files one-directive-per-line and parseable (R-021).
    if share.description.contains(['\\', '#']) {
        return Err(
            "description must not contain '\\' (line continuation) or '#' (comment)".to_string(),
        );
    }
    // The path is interpolated unquoted into ganesha.conf (`Path = …;`), whose
    // grammar uses ';' and braces. Reject anything that could close the
    // statement or the EXPORT block (SEC-2026-B4).
    if share.path.contains([';', '{', '}', '"', '#', '\\']) {
        return Err(format!(
            "path {:?} must not contain ';', '{{', '}}', '\"', '#' or '\\'",
            share.path
        ));
    }
    // `.zfs/snapshot` holds the dataset's snapshots. A share rooted there would
    // export every snapshot directly (and without the read-only shadow-copy
    // semantics), so it must never be a share path.
    if share.path.split('/').any(|part| part == ".zfs") {
        return Err(
            "share path must not contain a .zfs component (that exports the ZFS snapshot directory)"
                .to_string(),
        );
    }
    // Shadow copies and audit logging are Samba VFS features. Refusing them on
    // an NFS export prevents a share that silently does nothing on the server
    // it is actually served by.
    if share.shadow_copies && share.protocol != Protocol::Smb {
        return Err(format!(
            "shadowCopies is only supported on smb shares (protocol is {})",
            share.protocol.as_str()
        ));
    }
    if share.audit && share.protocol != Protocol::Smb {
        return Err(format!(
            "audit is only supported on smb shares (protocol is {})",
            share.protocol.as_str()
        ));
    }
    if share.encrypt_required && share.protocol != Protocol::Smb && share.protocol != Protocol::Afp
    {
        return Err(format!(
            "encryptRequired is only supported on smb/afp shares (protocol is {})",
            share.protocol.as_str()
        ));
    }
    if share.recycle_bin && share.protocol != Protocol::Smb {
        return Err(format!(
            "recycleBin is only supported on smb shares (protocol is {})",
            share.protocol.as_str()
        ));
    }
    for (kind, entries) in [
        ("allowed host", &share.allowed_hosts),
        ("valid user", &share.valid_users),
        ("valid group", &share.valid_groups),
    ] {
        for entry in entries {
            validate_no_control_chars(kind, entry)?;
            if entry.contains(';') || entry.contains('"') {
                return Err(format!("{kind} {entry:?} must not contain ';' or '\"'"));
            }
        }
    }
    Ok(())
}

fn validate_no_control_chars(kind: &str, value: &str) -> Result<(), String> {
    if value.contains(['\n', '\r', '\0', '\t']) {
        return Err(format!(
            "{kind} must not contain control characters (newline, tab or NUL)"
        ));
    }
    Ok(())
}

/// Trim entries, drop empties and de-duplicate while preserving order.
pub fn normalize_list(input: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(input.len());
    let mut seen = std::collections::HashSet::new();
    for v in input {
        let v = v.trim();
        if v.is_empty() || !seen.insert(v.to_string()) {
            continue;
        }
        out.push(v.to_string());
    }
    out
}

// Re-export the renderers for convenience.
pub use render::{access_list, effective_clients, sanitize_netbios_name};
pub use smbusers::{group_gid, normalize_nt_hash, NssGroup, PosixIdentity, SambaUserStore};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn share_name_validation() {
        assert!(validate_share_name("Media").is_ok());
        assert!(validate_share_name("").is_err());
        assert!(validate_share_name("a/b").is_err());
        assert!(validate_share_name("a\nb").is_err());
        assert!(validate_share_name(" padded ").is_err());
    }

    #[test]
    fn path_on_dataset_prefers_most_specific() {
        let mps = vec![
            "/var/mnt/tank".to_string(),
            "/var/mnt/tank/media".to_string(),
        ];
        assert_eq!(
            path_on_dataset("/var/mnt/tank/media/x", &mps),
            ("/var/mnt/tank/media".to_string(), true)
        );
        assert!(!path_on_dataset("/var/mnt/other", &mps).1);
    }

    #[test]
    fn share_path_rejects_config_structure_characters() {
        let mut share = Share {
            name: "media".into(),
            path: "/var/mnt/tank/media".into(),
            protocol: Protocol::Smb,
            description: String::new(),
            read_only: false,
            browseable: true,
            allowed_hosts: Vec::new(),
            valid_users: Vec::new(),
            valid_groups: Vec::new(),
            time_machine: false,
            no_root_squash: false,
            shadow_copies: false,
            audit: false,
            encrypt_required: false,
            recycle_bin: false,
            created_at: None,
            enabled: true,
            locked: false,
        };
        assert!(validate_share_fields(&share).is_ok());
        for path in [
            "/var/mnt/tank/x; Squash = No_Root_Squash",
            "/var/mnt/tank/x} EXPORT {",
            "/var/mnt/tank/x\"",
            "/var/mnt/tank/x#comment",
        ] {
            share.path = path.into();
            assert!(validate_share_fields(&share).is_err(), "{path}");
        }
    }

    #[test]
    fn manager_reports_whether_the_share_file_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("shares.json");
        assert!(
            Manager::new(missing.to_str().unwrap(), "/var/mnt").loaded(),
            "a missing store is a valid empty store on a fresh install"
        );

        let corrupt = dir.path().join("corrupt.json");
        std::fs::write(&corrupt, "{not json").unwrap();
        assert!(!Manager::new(corrupt.to_str().unwrap(), "/var/mnt").loaded());

        let empty = dir.path().join("empty.json");
        std::fs::write(&empty, "[]").unwrap();
        assert!(Manager::new(empty.to_str().unwrap(), "/var/mnt").loaded());

        let zero_byte = dir.path().join("zero.json");
        std::fs::write(&zero_byte, "").unwrap();
        assert!(Manager::new(zero_byte.to_str().unwrap(), "/var/mnt").loaded());

        // An empty path is an in-memory test manager, not a failed load.
        assert!(Manager::new("", "/var/mnt").loaded());
    }

    #[test]
    fn missing_store_allows_the_first_share_and_is_created() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("shares.json");
        let mut mgr = Manager::new(store.to_str().unwrap(), "/var/mnt");
        assert!(mgr.loaded());

        let req = CreateShareRequest {
            name: "media".into(),
            path: "/var/mnt/tank/media".into(),
            ..Default::default()
        };
        mgr.create(&req).unwrap();
        assert!(store.exists(), "the first save must create the store");

        let reloaded = Manager::new(store.to_str().unwrap(), "/var/mnt");
        assert!(reloaded.loaded());
        assert_eq!(reloaded.list().len(), 1);
        assert_eq!(reloaded.list()[0].name, "media");
    }

    #[test]
    fn corrupt_share_store_is_backed_up_and_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("shares.json");
        std::fs::write(&store, "{not json").unwrap();

        let mut mgr = Manager::new(store.to_str().unwrap(), "/var/mnt");
        assert!(!mgr.loaded());
        let err = mgr.require_loaded().unwrap_err();
        assert!(err.contains("corrupt"), "{err}");
        assert!(err.contains(".corrupt-"), "{err}");

        let backups: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".corrupt-"))
            .collect();
        assert_eq!(backups.len(), 1, "one corrupt backup expected");
        assert_eq!(
            std::fs::read_to_string(backups[0].path()).unwrap(),
            "{not json"
        );

        let req = CreateShareRequest {
            name: "media".into(),
            path: "/var/mnt/tank/media".into(),
            ..Default::default()
        };
        let err = mgr.create(&req).unwrap_err();
        assert!(err.contains("corrupt"), "{err}");
        // The unparsed file is still in place, untouched.
        assert_eq!(std::fs::read_to_string(&store).unwrap(), "{not json");
        assert!(mgr.list().is_empty());
    }

    #[test]
    fn failed_save_does_not_change_in_memory_shares() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("shares.json");
        std::fs::write(&store, "[]").unwrap();
        let blocker = dir.path().join("blocked");
        std::fs::write(&blocker, "not a directory").unwrap();

        let mut mgr = Manager::new(store.to_str().unwrap(), "/var/mnt");
        assert!(mgr.loaded());
        mgr.config_path = blocker.join("shares.json").to_string_lossy().into_owned();

        let req = CreateShareRequest {
            name: "media".into(),
            path: "/var/mnt/tank/media".into(),
            ..Default::default()
        };
        assert!(mgr.create(&req).is_err());
        assert!(
            mgr.list().is_empty(),
            "a failed save must not leave the share in memory"
        );
        assert_eq!(std::fs::read_to_string(&store).unwrap(), "[]");
    }

    #[test]
    fn share_name_rejects_config_structure_characters() {
        for name in ["a\\b", "a#b", "a{b", "a}b"] {
            assert!(validate_share_name(name).is_err(), "{name}");
        }
    }

    #[test]
    fn description_and_path_reject_line_continuations_and_comments() {
        let mut share = Share {
            name: "media".into(),
            path: "/var/mnt/tank/media".into(),
            protocol: Protocol::Smb,
            description: String::new(),
            read_only: false,
            browseable: true,
            allowed_hosts: Vec::new(),
            valid_users: Vec::new(),
            valid_groups: Vec::new(),
            time_machine: false,
            no_root_squash: false,
            shadow_copies: false,
            audit: false,
            encrypt_required: false,
            recycle_bin: false,
            created_at: None,
            enabled: true,
            locked: false,
        };
        for description in ["line\\", "comment # hidden"] {
            share.description = description.into();
            assert!(validate_share_fields(&share).is_err(), "{description}");
        }
        share.description.clear();
        share.path = "/var/mnt/tank/media\\".into();
        assert!(validate_share_fields(&share).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn share_path_rejects_symlink_components() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("data");
        std::fs::create_dir_all(base.join("media")).unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(outside.join("sub")).unwrap();
        symlink(&outside, base.join("link")).unwrap();

        let mgr = Manager::new("", base.to_str().unwrap());
        assert!(mgr
            .validate_path(base.join("media").to_str().unwrap())
            .is_ok());

        let err = mgr
            .validate_path(base.join("link").to_str().unwrap())
            .unwrap_err();
        assert!(err.contains("symlink"), "{err}");

        let err = mgr
            .validate_path(base.join("link/sub").to_str().unwrap())
            .unwrap_err();
        assert!(err.contains("symlink"), "{err}");
    }

    #[test]
    fn normalize_list_dedupes() {
        let out = normalize_list(&[" a ".into(), "b".into(), "a".into(), "".into()]);
        assert_eq!(out, vec!["a", "b"]);
    }

    #[test]
    fn clean_path_resolves_traversal() {
        assert_eq!(
            clean_path("/var/mnt/tank/../tank/media"),
            "/var/mnt/tank/media"
        );
        assert_eq!(clean_path("/var/mnt/tank/"), "/var/mnt/tank");
    }

    fn locked_dataset(name: &str, mountpoint: &str) -> crate::agent::Dataset {
        crate::agent::Dataset {
            name: name.into(),
            mountpoint: mountpoint.into(),
            encryption: "aes-256-gcm".into(),
            keystatus: "unavailable".into(),
            encryption_root: name.into(),
            ..Default::default()
        }
    }

    fn plain_dataset(name: &str, mountpoint: &str) -> crate::agent::Dataset {
        crate::agent::Dataset {
            name: name.into(),
            mountpoint: mountpoint.into(),
            encryption: "off".into(),
            keystatus: "none".into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_share_on_a_locked_dataset_is_skipped_and_restored_on_unlock() {
        let mut m = Manager::new("", "/var/mnt");
        m.create(&CreateShareRequest {
            name: "media".into(),
            path: "/var/mnt/tank/media".into(),
            protocol: Protocol::Smb,
            ..Default::default()
        })
        .unwrap();
        m.create(&CreateShareRequest {
            name: "docs".into(),
            path: "/var/mnt/tank/docs".into(),
            protocol: Protocol::Nfs,
            ..Default::default()
        })
        .unwrap();

        // Lock tank/media (but not tank/docs): the media share becomes locked
        // and is dropped from both renderers, while docs is still served.
        let datasets = vec![
            plain_dataset("tank", "/var/mnt/tank"),
            locked_dataset("tank/media", "/var/mnt/tank/media"),
            plain_dataset("tank/docs", "/var/mnt/tank/docs"),
        ];
        let locked = m.apply_locked_state(&datasets);
        assert_eq!(locked, vec!["media".to_string()]);
        assert!(m.get("media").unwrap().locked);
        assert!(!m.get("docs").unwrap().locked);

        let samba = m.generate_samba_config();
        assert!(!samba.contains("[media]"), "locked SMB share was served");
        // The NFS share on an unlocked dataset is still exported.
        assert!(m.generate_ganesha_config().contains("Pseudo = /docs;"));

        // Unlock: the next apply clears the flag and the share is served again.
        let unlocked = vec![
            plain_dataset("tank", "/var/mnt/tank"),
            plain_dataset("tank/media", "/var/mnt/tank/media"),
            plain_dataset("tank/docs", "/var/mnt/tank/docs"),
        ];
        assert!(m.apply_locked_state(&unlocked).is_empty());
        assert!(m.generate_samba_config().contains("[media]"));
        assert!(m.generate_ganesha_config().contains("Pseudo = /docs;"));
    }

    #[test]
    fn a_share_below_a_locked_dataset_is_skipped_and_prefix_siblings_are_not() {
        let mut m = Manager::new("", "/var/mnt");
        m.create(&CreateShareRequest {
            name: "nested".into(),
            path: "/var/mnt/tank/media/movies".into(),
            protocol: Protocol::Smb,
            ..Default::default()
        })
        .unwrap();
        m.create(&CreateShareRequest {
            name: "sibling".into(),
            path: "/var/mnt/tank/media2".into(),
            protocol: Protocol::Smb,
            ..Default::default()
        })
        .unwrap();

        let datasets = vec![locked_dataset("tank/media", "/var/mnt/tank/media")];
        let locked = m.apply_locked_state(&datasets);
        // Only the share beneath the locked dataset is skipped; the
        // `/tank/media2` sibling shares a string prefix but is not on it.
        assert_eq!(locked, vec!["nested".to_string()]);
    }

    #[test]
    fn a_locked_share_is_not_counted_as_applied() {
        let mut m = Manager::new("", "/var/mnt");
        m.create(&CreateShareRequest {
            name: "media".into(),
            path: "/var/mnt/tank/media".into(),
            protocol: Protocol::Smb,
            enabled: Some(true),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(m.render_config_bundle().share_count, 1);

        m.apply_locked_state(&[locked_dataset("tank/media", "/var/mnt/tank/media")]);
        assert_eq!(m.render_config_bundle().share_count, 0);
    }

    #[test]
    fn the_transient_locked_flag_is_never_persisted() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("shares.json");
        let mut m = Manager::new(store.to_str().unwrap(), "/var/mnt");
        m.create(&CreateShareRequest {
            name: "media".into(),
            path: "/var/mnt/tank/media".into(),
            protocol: Protocol::Smb,
            ..Default::default()
        })
        .unwrap();
        m.apply_locked_state(&[locked_dataset("tank/media", "/var/mnt/tank/media")]);
        // A later mutation rewrites the whole store while `media` is locked.
        m.create(&CreateShareRequest {
            name: "docs".into(),
            path: "/var/mnt/tank/docs".into(),
            protocol: Protocol::Smb,
            ..Default::default()
        })
        .unwrap();

        let text = std::fs::read_to_string(&store).unwrap();
        assert!(
            !text.contains("\"locked\": true"),
            "the transient locked flag leaked into the store: {text}"
        );
        let reloaded = Manager::new(store.to_str().unwrap(), "/var/mnt");
        let media = reloaded.get("media").expect("media share reloads");
        assert!(!media.locked, "a restarted share must not start locked");
    }

    #[test]
    fn locked_state_differs_only_when_a_flag_would_move() {
        let mut m = Manager::new("", "/var/mnt");
        m.create(&CreateShareRequest {
            name: "media".into(),
            path: "/var/mnt/tank/media".into(),
            protocol: Protocol::Smb,
            ..Default::default()
        })
        .unwrap();
        let locked = [locked_dataset("tank/media", "/var/mnt/tank/media")];
        let unlocked = [crate::agent::Dataset {
            keystatus: "available".into(),
            ..locked_dataset("tank/media", "/var/mnt/tank/media")
        }];

        // From the persisted all-false state, a locked read is a change.
        assert!(m.locked_state_differs(&locked));
        m.apply_locked_state(&locked);
        // Until the push is acknowledged the tick keeps retrying; once it is,
        // re-reading the same state is not a change.
        assert!(m.needs_apply());
        m.mark_applied();
        assert!(!m.locked_state_differs(&locked));
        // Unlocking moves the flag back.
        assert!(m.locked_state_differs(&unlocked));
    }

    #[test]
    fn a_failed_read_withdraws_only_shares_under_a_known_encrypted_dataset() {
        let mut m = Manager::new("", "/var/mnt");
        for (name, path) in [
            ("enc", "/var/mnt/tank/enc"),
            ("plain", "/var/mnt/tank/plain"),
        ] {
            m.create(&CreateShareRequest {
                name: name.into(),
                path: path.into(),
                protocol: Protocol::Smb,
                ..Default::default()
            })
            .unwrap();
        }

        // An earlier successful read saw both datasets, only `enc` encrypted
        // and unlocked.
        let snapshot = vec![
            crate::agent::Dataset {
                name: "tank/enc".into(),
                mountpoint: "/var/mnt/tank/enc".into(),
                encryption: "aes-256-gcm".into(),
                keystatus: "available".into(),
                encryption_root: "tank/enc".into(),
                ..Default::default()
            },
            plain_dataset("tank/plain", "/var/mnt/tank/plain"),
        ];
        m.record_dataset_snapshot(&snapshot);
        assert!(m.apply_locked_state(&snapshot).is_empty());
        m.mark_applied();
        assert!(!m.needs_apply());

        // The encryption state is now unreadable. The share under the
        // encrypted dataset is withdrawn; the plain share keeps serving.
        let locked = m.withdraw_on_unknown_lock_state();
        assert_eq!(locked, vec!["enc".to_string()]);
        assert!(m.get("enc").unwrap().locked);
        assert!(!m.get("plain").unwrap().locked);
        assert!(m.needs_apply(), "the withdrawal must be pushed");

        // Rendering reflects the withdrawal: only the plain share is served.
        let bundle = m.render_config_bundle();
        assert!(
            bundle.samba_conf.contains("[plain]"),
            "{}",
            bundle.samba_conf
        );
        assert!(
            !bundle.samba_conf.contains("[enc]"),
            "{}",
            bundle.samba_conf
        );
        assert_eq!(bundle.share_count, 1);
    }

    #[test]
    fn a_cold_start_read_failure_withdraws_every_share() {
        let mut m = Manager::new("", "/var/mnt");
        for (name, path) in [
            ("enc", "/var/mnt/tank/enc"),
            ("plain", "/var/mnt/tank/plain"),
        ] {
            m.create(&CreateShareRequest {
                name: name.into(),
                path: path.into(),
                protocol: Protocol::Smb,
                ..Default::default()
            })
            .unwrap();
        }

        // No successful read has ever happened, so every state is unknown.
        let locked = m.withdraw_on_unknown_lock_state();
        assert_eq!(locked, vec!["enc".to_string(), "plain".to_string()]);
        assert_eq!(m.render_config_bundle().share_count, 0);
    }

    #[test]
    fn a_read_that_omits_a_dataset_keeps_the_fail_closed_basis() {
        // The remembered encrypted set must be a union, not a replacement: a
        // read that omits the encrypted dataset (an unimported pool, a dataset
        // created since the last listing) must not erase the basis, or a later
        // read failure would serve the share.
        let mut m = Manager::new("", "/var/mnt");
        m.create(&CreateShareRequest {
            name: "enc".into(),
            path: "/var/mnt/tank/enc".into(),
            protocol: Protocol::Smb,
            ..Default::default()
        })
        .unwrap();
        let encrypted = vec![crate::agent::Dataset {
            name: "tank/enc".into(),
            mountpoint: "/var/mnt/tank/enc".into(),
            encryption: "aes-256-gcm".into(),
            keystatus: "available".into(),
            encryption_root: "tank/enc".into(),
            ..Default::default()
        }];
        m.record_dataset_snapshot(&encrypted);

        // A later read omits the encrypted dataset entirely (its pool is not
        // imported). The basis must survive, so a read failure still withdraws.
        m.record_dataset_snapshot(&[]);
        let locked = m.withdraw_on_unknown_lock_state();
        assert_eq!(locked, vec!["enc".to_string()]);
        assert!(m.get("enc").unwrap().locked);

        // A read that still lists the dataset as encrypted keeps it too.
        let mut m = Manager::new("", "/var/mnt");
        m.create(&CreateShareRequest {
            name: "enc".into(),
            path: "/var/mnt/tank/enc".into(),
            protocol: Protocol::Smb,
            ..Default::default()
        })
        .unwrap();
        m.record_dataset_snapshot(&encrypted);
        m.record_dataset_snapshot(&encrypted);
        assert!(m
            .withdraw_on_unknown_lock_state()
            .contains(&"enc".to_string()));
    }

    #[test]
    fn a_read_prunes_a_remembered_dataset_only_when_it_proves_it_plain_or_gone() {
        // An entry leaves the basis when the read shows the dataset still exists
        // and is unencrypted, or the dataset is gone and no share references it.
        let mut m = Manager::new("", "/var/mnt");
        m.create(&CreateShareRequest {
            name: "enc".into(),
            path: "/var/mnt/tank/enc".into(),
            protocol: Protocol::Smb,
            ..Default::default()
        })
        .unwrap();
        m.create(&CreateShareRequest {
            name: "unrelated".into(),
            path: "/var/mnt/tank/plain".into(),
            protocol: Protocol::Smb,
            ..Default::default()
        })
        .unwrap();
        let encrypted = vec![
            crate::agent::Dataset {
                name: "tank/enc".into(),
                mountpoint: "/var/mnt/tank/enc".into(),
                encryption: "aes-256-gcm".into(),
                keystatus: "available".into(),
                encryption_root: "tank/enc".into(),
                ..Default::default()
            },
            plain_dataset("tank/plain", "/var/mnt/tank/plain"),
        ];
        m.record_dataset_snapshot(&encrypted);
        // Now the dataset exists but reports encryption off: prune it.
        let plain = vec![
            plain_dataset("tank/enc", "/var/mnt/tank/enc"),
            plain_dataset("tank/plain", "/var/mnt/tank/plain"),
        ];
        m.record_dataset_snapshot(&plain);
        // The share is under `tank/enc`, now proven plain, so a read failure
        // leaves it serving.
        assert!(m.withdraw_on_unknown_lock_state().is_empty());
        assert!(!m.get("enc").unwrap().locked);

        // Re-remember it, then omit it from a read with no referencing share:
        // the entry is pruned because nothing depends on it.
        let mut m = Manager::new("", "/var/mnt");
        m.create(&CreateShareRequest {
            name: "plain".into(),
            path: "/var/mnt/tank/plain".into(),
            protocol: Protocol::Smb,
            ..Default::default()
        })
        .unwrap();
        m.record_dataset_snapshot(&encrypted);
        m.record_dataset_snapshot(&[plain_dataset("tank/plain", "/var/mnt/tank/plain")]);
        // `tank/enc` is gone and unreferenced, `tank/plain` is plain; a read
        // failure withdraws nothing.
        assert!(m.withdraw_on_unknown_lock_state().is_empty());
    }

    #[test]
    fn a_failed_push_keeps_the_apply_pending_until_acknowledged() {
        let mut m = Manager::new("", "/var/mnt");
        m.create(&CreateShareRequest {
            name: "media".into(),
            path: "/var/mnt/tank/media".into(),
            protocol: Protocol::Smb,
            ..Default::default()
        })
        .unwrap();
        let locked = [locked_dataset("tank/media", "/var/mnt/tank/media")];

        assert!(m.locked_state_differs(&locked));
        m.apply_locked_state(&locked);
        // The flag moved but the node has not acknowledged it yet.
        assert!(m.needs_apply());
        assert!(
            m.locked_state_differs(&locked),
            "a pending apply must keep the tick retrying even when the flags match"
        );

        m.mark_applied();
        assert!(!m.needs_apply());
        assert!(!m.locked_state_differs(&locked));

        let unlocked = [crate::agent::Dataset {
            keystatus: "available".into(),
            ..locked_dataset("tank/media", "/var/mnt/tank/media")
        }];
        // Unlocking moves the flag back.
        assert!(m.locked_state_differs(&unlocked));
    }
}
