//! Dataset listing, validation, creation and destruction (port of
//! `zfs/dataset.go`).

use super::devices::validate_pool_name;
use super::{ZfsClient, ZFS_BIN};
use crate::zfs::validation::{ZfsError, ZfsResult};
use crate::zfs::{Dataset, SnapshotDetail, SnapshotSchedule};
use crate::{conflict, invalid};

/// The only snapshot user property Naslos writes: the id of the storage
/// schedule that created the snapshot. Retention uses it instead of trusting a
/// name prefix, so a user snapshot can never be mistaken for a scheduled one.
pub const SNAPSHOT_SCHEDULE_PROPERTY: &str = "user:naslos:schedule";

/// Validate a schedule id used as a snapshot property value. The API generates
/// lowercase hex ids; the wider ZFS-safe charset keeps older store values
/// readable while still refusing whitespace, control characters and anything
/// that could look like an option.
pub fn validate_schedule_id(value: &str) -> ZfsResult<()> {
    if value.is_empty() {
        return Err(ZfsError::Validation("schedule id is required".into()));
    }
    if value.len() > 128 {
        return Err(ZfsError::Validation(
            "schedule id must be 128 characters or fewer".into(),
        ));
    }
    if value.starts_with('-') {
        return Err(invalid!("schedule id {:?} must not start with '-'", value));
    }
    if !value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '+' | '-'))
    {
        return Err(invalid!(
            "schedule id {:?} must be letters, digits, '.', '_', ':', '+' or '-'",
            value
        ));
    }
    Ok(())
}

/// Validate a snapshot hold tag. ZFS accepts an arbitrary tag, so refuse
/// whitespace, control characters and a leading `-` (which `zfs hold` could
/// read as an option).
pub fn validate_hold_tag(value: &str) -> ZfsResult<()> {
    if value.is_empty() {
        return Err(ZfsError::Validation("hold tag is required".into()));
    }
    if value.len() > 128 {
        return Err(ZfsError::Validation(
            "hold tag must be 128 characters or fewer".into(),
        ));
    }
    if value.starts_with('-') {
        return Err(invalid!("hold tag {:?} must not start with '-'", value));
    }
    if value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(invalid!(
            "hold tag {:?} must not contain whitespace or control characters",
            value
        ));
    }
    Ok(())
}

/// Split one `zfs holds -H` output row (`name\ttag\ttimestamp`) into
/// `(snapshot@path, tag)`. `-H` emits tab-separated fields with no header, so a
/// tag may contain spaces without ambiguity.
fn parse_hold_line(line: &str) -> Option<(String, String)> {
    let line = line.trim_end_matches(['\r', '\n']);
    if line.is_empty() {
        return None;
    }
    let mut fields = line.split('\t');
    let path = fields.next()?.trim();
    let tag = fields.next()?.to_string();
    if path.is_empty() || tag.is_empty() {
        return None;
    }
    Some((path.to_string(), tag))
}

/// `humanBytes` from the Go agent: powers of 1024, one decimal below 10.
pub fn human_bytes(n: i64) -> String {
    const UNIT: i64 = 1024;
    if n < UNIT {
        return format!("{n}B");
    }
    let units = ['K', 'M', 'G', 'T', 'P', 'E'];
    let mut value = n as f64;
    let mut i: i32 = -1;
    while value >= UNIT as f64 && i < units.len() as i32 - 1 {
        value /= UNIT as f64;
        i += 1;
    }
    let unit = units[i.max(0) as usize];
    if value < 10.0 {
        format!("{value:.1}{unit}")
    } else {
        format!("{value:.0}{unit}")
    }
}

/// ZFS-safe dataset component charset: `^[A-Za-z0-9][A-Za-z0-9._-]*$`.
fn is_valid_dataset_component(part: &str) -> bool {
    let mut chars = part.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// `^[0-9]+(\.[0-9]+)?[KMGTPE]?$`.
pub(crate) fn matches_size(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    let digits = |b: u8| b.is_ascii_digit();
    if i >= bytes.len() || !digits(bytes[i]) {
        return false;
    }
    while i < bytes.len() && digits(bytes[i]) {
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        if i >= bytes.len() || !digits(bytes[i]) {
            return false;
        }
        while i < bytes.len() && digits(bytes[i]) {
            i += 1;
        }
    }
    if i < bytes.len() {
        if !matches!(bytes[i], b'K' | b'M' | b'G' | b'T' | b'P' | b'E') {
            return false;
        }
        i += 1;
    }
    i == bytes.len()
}

pub(crate) fn valid_compression(v: &str) -> bool {
    matches!(
        v,
        "on" | "off" | "lz4" | "zstd" | "zstd-fast" | "gzip" | "gzip-1" | "gzip-9" | "lzjb" | "zle"
    )
}

pub(crate) fn is_dataset_option_key(k: &str) -> bool {
    matches!(
        k,
        "compression"
            | "quota"
            | "recordsize"
            | "atime"
            | "copies"
            | "readonly"
            | "special_small_blocks"
            | "encryption"
            | "keyformat"
    )
}

/// Validate a dataset name relative to its pool.
pub fn validate_dataset_name(name: &str) -> ZfsResult<()> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(ZfsError::Validation("dataset name is required".into()));
    }
    if trimmed != name {
        return Err(ZfsError::Validation(
            "dataset name must not start or end with whitespace".into(),
        ));
    }
    if trimmed.len() > 200 {
        return Err(ZfsError::Validation(
            "dataset name must be 200 characters or fewer".into(),
        ));
    }
    if trimmed.starts_with('/') {
        return Err(ZfsError::Validation(
            "dataset name must be relative to its pool, not a path".into(),
        ));
    }
    if trimmed.contains('@') {
        return Err(ZfsError::Validation(
            "dataset name must not contain '@' (that is a snapshot)".into(),
        ));
    }
    for part in trimmed.split('/') {
        if !is_valid_dataset_component(part) {
            return Err(invalid!(
                "invalid dataset name {:?}: each part must start with a letter or digit and contain only letters, digits, '.', '_' or '-'",
                trimmed
            ));
        }
    }
    Ok(())
}

/// Validate the properties a dataset is created with.
pub fn validate_dataset_options(
    options: &std::collections::HashMap<String, String>,
) -> ZfsResult<()> {
    // Encryption shape is validated before any option can reach
    // `zfs create -o`. A passphrase-keyed request is still refused (FR-ENC-05).
    // Key material is never an option: a passphrase or raw key in `options`
    // falls through to the allow-list below and is rejected.
    super::encryption::validate_create_options(options)?;
    for (key, raw) in options {
        let value = raw.trim();
        if matches!(key.as_str(), "volblocksize" | "volsize" | "volmode") {
            return Err(invalid!("{key} is a zvol property; create a zvol instead"));
        }
        if !is_dataset_option_key(key) {
            return Err(invalid!("unsupported dataset option {:?}", key));
        }
        match key.as_str() {
            "compression" => {
                if !valid_compression(value) {
                    return Err(invalid!("unsupported compression {:?}", value));
                }
            }
            "quota" => {
                if !value.is_empty() && value != "none" && !matches_size(value) {
                    return Err(invalid!(
                        "invalid quota {:?}: use a size such as 500G, or none to remove it",
                        value
                    ));
                }
            }
            "recordsize" => {
                if !matches_size(value) {
                    return Err(invalid!("invalid recordsize {:?}", value));
                }
            }
            "atime" | "readonly" => {
                if value != "on" && value != "off" {
                    return Err(invalid!("{} must be on or off", key));
                }
            }
            "copies" => match value {
                "1" | "2" | "3" => {}
                _ => return Err(ZfsError::Validation("copies must be 1, 2 or 3".into())),
            },
            "special_small_blocks" => validate_special_small_blocks(value)?,
            _ => {}
        }
    }
    Ok(())
}

/// The only dataset properties an edit may change after creation
/// (FR-STO-17). Create-only properties (encryption, key material, mountpoint,
/// canmount, …) are deliberately absent.
pub const DATASET_UPDATE_PROPERTIES: &[&str] = &[
    "compression",
    "recordsize",
    "atime",
    "quota",
    "refquota",
    "reservation",
    "special_small_blocks",
    "snapdir",
];

/// Validate the property edit allow-list. The same rules as dataset creation
/// apply, plus `refquota`, `reservation` and `snapdir`.
pub fn validate_dataset_update_options(
    options: &std::collections::HashMap<String, String>,
) -> ZfsResult<()> {
    if options.is_empty() {
        return Err(ZfsError::Validation("no dataset properties to set".into()));
    }
    for (key, raw) in options {
        if !DATASET_UPDATE_PROPERTIES.contains(&key.as_str()) {
            return Err(invalid!(
                "unsupported dataset property {:?}: allowed properties are {}",
                key,
                DATASET_UPDATE_PROPERTIES.join(", ")
            ));
        }
        let value = raw.trim();
        match key.as_str() {
            "compression" => {
                if !valid_compression(value) {
                    return Err(invalid!("unsupported compression {:?}", value));
                }
            }
            "recordsize" => {
                if !matches_size(value) {
                    return Err(invalid!("invalid recordsize {:?}", value));
                }
            }
            "atime" => {
                if value != "on" && value != "off" {
                    return Err(invalid!("atime must be on or off"));
                }
            }
            "quota" | "refquota" | "reservation" => {
                if !value.is_empty() && value != "none" && !matches_size(value) {
                    return Err(invalid!(
                        "invalid {key} {:?}: use a size such as 500G, or none to remove it",
                        value
                    ));
                }
            }
            "special_small_blocks" => validate_special_small_blocks(value)?,
            "snapdir" => {
                if value != "hidden" && value != "visible" {
                    return Err(invalid!("snapdir must be hidden or visible"));
                }
            }
            _ => unreachable!("the allow-list was checked above"),
        }
    }
    Ok(())
}

/// Normalise an edit value to the token `zfs set` receives. Empty quota,
/// refquota and reservation values mean "none" and `special_small_blocks=none`
/// means `0`, so the UI can clear a property without knowing the internal
/// token.
pub(crate) fn normalize_update_value(key: &str, raw: &str) -> String {
    let value = raw.trim();
    match key {
        "quota" | "refquota" | "reservation" if value.is_empty() || value == "none" => {
            "none".to_string()
        }
        "special_small_blocks" if value.is_empty() || value == "none" => "0".to_string(),
        _ => value.to_string(),
    }
}

/// `special_small_blocks` is `0`/`none` or a power of two from 512 bytes to
/// 1 MiB (FR-STO-14). A value that is not a size would reach `zfs set` and
/// fail with a message that leaks the exact command line; refuse it here.
pub fn validate_special_small_blocks(raw: &str) -> ZfsResult<()> {
    let value = raw.trim();
    if value.is_empty() || value == "0" || value == "none" {
        return Ok(());
    }
    if !matches_size(value) {
        return Err(invalid!(
            "invalid special_small_blocks {:?}: use 0/none or a size such as 32K",
            value
        ));
    }
    let bytes =
        size_bytes(value).ok_or_else(|| invalid!("invalid special_small_blocks {:?}", value))?;
    if !(512..=1024 * 1024).contains(&bytes) || !bytes.is_power_of_two() {
        return Err(invalid!(
            "special_small_blocks {:?} must be a power of two from 512 bytes to 1M",
            value
        ));
    }
    Ok(())
}

/// A validated ZFS size (`10G`, `1.5T`, `4096`) in bytes.
pub(crate) fn size_bytes(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if !matches_size(s) {
        return None;
    }
    let (number, unit) = match s.as_bytes().last() {
        Some(b'K') => (&s[..s.len() - 1], 1024u64),
        Some(b'M') => (&s[..s.len() - 1], 1024u64.pow(2)),
        Some(b'G') => (&s[..s.len() - 1], 1024u64.pow(3)),
        Some(b'T') => (&s[..s.len() - 1], 1024u64.pow(4)),
        Some(b'P') => (&s[..s.len() - 1], 1024u64.pow(5)),
        Some(b'E') => (&s[..s.len() - 1], 1024u64.pow(6)),
        _ => (s, 1),
    };
    let value: f64 = number.parse().ok()?;
    if !value.is_finite() || value <= 0.0 {
        return None;
    }
    let bytes = value * unit as f64;
    if bytes >= u64::MAX as f64 || bytes.fract() != 0.0 {
        return None;
    }
    Some(bytes as u64)
}

/// Validate a full dataset path: an existing-looking pool plus one or more
/// components.
///
/// More permissive than [`validate_dataset_name`] because it also covers
/// datasets that already exist and predate the creation rules (for example
/// TrueNAS's `.system` tree). It rejects absolute paths, snapshots, and
/// empty/`.`/`..` components.
pub fn validate_dataset_path(name: &str) -> ZfsResult<()> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(ZfsError::Validation("dataset name is required".into()));
    }
    if trimmed != name {
        return Err(invalid!(
            "dataset {:?} must not start or end with whitespace",
            name
        ));
    }
    if trimmed.starts_with('/') {
        return Err(invalid!(
            "dataset {:?} must be relative to its pool, not an absolute path",
            name
        ));
    }
    if trimmed.contains('@') {
        return Err(invalid!(
            "dataset {:?} must not contain '@' (that is a snapshot)",
            name
        ));
    }
    let parts: Vec<&str> = trimmed.split('/').collect();
    if parts.len() < 2 {
        return Err(invalid!("dataset {:?} must be <pool>/<name>", name));
    }
    validate_pool_name(parts[0])?;
    for part in &parts[1..] {
        if part.is_empty() || *part == "." || *part == ".." {
            return Err(invalid!("invalid dataset path {:?}", name));
        }
        if part.chars().any(char::is_control) {
            return Err(invalid!("invalid dataset path {:?}", name));
        }
    }
    Ok(())
}

/// Validate a path for a *new* dataset: every component after the pool must
/// pass the strict creation charset.
pub fn validate_new_dataset_path(name: &str) -> ZfsResult<()> {
    let parts: Vec<&str> = name.split('/').collect();
    if parts.len() >= 2 {
        // Run the strict check first so a new name never gets the looser
        // "invalid dataset path" message meant for existing `.system` trees.
        validate_dataset_name(&parts[1..].join("/"))?;
    }
    validate_dataset_path(name)
}

/// The mount state captured before the stale-mount ladder changes anything.
struct DatasetSnapshot {
    mountpoint: String,
    canmount: String,
    mounted: bool,
    guid: String,
    createtxg: String,
}

/// Append a restore failure to the primary error instead of hiding it.
fn restore_note(restore: Result<(), String>) -> String {
    match restore {
        Ok(()) => String::new(),
        Err(e) => format!("; the original mount state could not be restored: {e}"),
    }
}

impl ZfsClient {
    /// Every dataset on the node, with exact and human sizes.
    pub async fn all_datasets(&self) -> ZfsResult<Vec<Dataset>> {
        let out = match self
            .host_exec(
                ZFS_BIN,
                &strings(&[
                    "list",
                    "-H",
                    "-p",
                    "-o",
                    "name,used,avail,refer,mountpoint,mounted,encryption,keystatus,encryptionroot,keyformat,guid,acltype,quota,refquota,origin",
                    "-t",
                    "filesystem",
                    "-r",
                ]),
            )
            .await
        {
            Ok(out) => out,
            Err(e) => return Err(ZfsError::Other(format!("listing datasets: {}", e.message))),
        };

        let mut datasets = Vec::new();
        for line in out.trim().split('\n') {
            if line.is_empty() {
                continue;
            }
            let fields: Vec<&str> = line.split('\t').collect();
            if fields.len() < 5 {
                continue;
            }
            let used_bytes: i64 = fields[1].parse().unwrap_or(0);
            let avail_bytes: i64 = fields[2].parse().unwrap_or(0);
            let refer_bytes: i64 = fields[3].parse().unwrap_or(0);
            datasets.push(Dataset {
                name: fields[0].to_string(),
                used: human_bytes(used_bytes),
                used_bytes,
                referenced_bytes: refer_bytes,
                avail: human_bytes(avail_bytes),
                refer: human_bytes(refer_bytes),
                mountpoint: fields[4].to_string(),
                mounted: fields.len() > 5 && fields[5] == "yes",
                encryption: fields.get(6).copied().unwrap_or_default().to_string(),
                keystatus: normalise_keystatus(fields.get(7).copied().unwrap_or_default()),
                encryption_root: normalise_encryption_root(
                    fields.get(8).copied().unwrap_or_default(),
                ),
                key_format: normalise_encryption_root(fields.get(9).copied().unwrap_or_default()),
                guid: fields
                    .get(10)
                    .copied()
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
                acltype: fields
                    .get(11)
                    .copied()
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
                quota_bytes: parse_optional_bytes(fields.get(12).copied()),
                refquota_bytes: parse_optional_bytes(fields.get(13).copied()),
                origin: normalise_encryption_root(fields.get(14).copied().unwrap_or_default()),
            });
        }
        Ok(datasets)
    }

    /// Datasets in a pool (human-readable sizes as `zfs list` prints them).
    pub async fn datasets(&self, pool: &str) -> ZfsResult<Vec<Dataset>> {
        validate_pool_name(pool)?;
        let out = match self
            .host_exec(
                ZFS_BIN,
                &strings(&[
                    "list",
                    "-H",
                    "-o",
                    "name,used,avail,refer,mountpoint,mounted,encryption,keystatus,encryptionroot,keyformat,guid,acltype,origin",
                    "-r",
                    pool,
                ]),
            )
            .await
        {
            Ok(out) => out,
            Err(e) => return Err(ZfsError::Other(format!("listing datasets: {}", e.message))),
        };

        let mut datasets = Vec::new();
        for line in out.trim().split('\n') {
            if line.is_empty() {
                continue;
            }
            let fields: Vec<&str> = line.split('\t').collect();
            if fields.len() < 5 {
                continue;
            }
            datasets.push(Dataset {
                name: fields[0].to_string(),
                used: fields[1].to_string(),
                avail: fields[2].to_string(),
                refer: fields[3].to_string(),
                mountpoint: fields[4].to_string(),
                used_bytes: 0,
                // `datasets()` prints human sizes (no `-p`), so the exact
                // referenced bytes are not read here either (FR-ALT-11 uses
                // `all_datasets()`).
                referenced_bytes: 0,
                mounted: fields.len() > 5 && fields[5] == "yes",
                encryption: fields.get(6).copied().unwrap_or_default().to_string(),
                keystatus: normalise_keystatus(fields.get(7).copied().unwrap_or_default()),
                encryption_root: normalise_encryption_root(
                    fields.get(8).copied().unwrap_or_default(),
                ),
                key_format: normalise_encryption_root(fields.get(9).copied().unwrap_or_default()),
                guid: fields
                    .get(10)
                    .copied()
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
                acltype: fields
                    .get(11)
                    .copied()
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
                // `datasets()` prints human sizes (no `-p`), so an exact quota
                // is not read here; FR-ALT-12 uses `all_datasets()`.
                quota_bytes: None,
                refquota_bytes: None,
                origin: normalise_encryption_root(fields.get(12).copied().unwrap_or_default()),
            });
        }
        Ok(datasets)
    }

    /// Create a dataset (`-p` so nested names create their parents).
    ///
    /// An encryption request needs key material, so it must go through
    /// [`Self::create_dataset_with_secret`]; this entry point refuses one
    /// instead of creating a dataset whose key would be lost on the next boot.
    pub async fn create_dataset(
        &self,
        name: &str,
        options: &std::collections::HashMap<String, String>,
    ) -> ZfsResult<()> {
        self.create_dataset_with_secret(name, options, None).await
    }

    /// Destroy a dataset, recovering from the AV-8 stale-mount "busy" case.
    ///
    /// Every failure path restores the original `mountpoint`/`canmount` and
    /// remounts a dataset the ladder unmounted: a refused destroy must leave
    /// the dataset exactly as it was. The dataset GUID is re-checked before
    /// each retry so a name that was destroyed and recreated in between is
    /// never mistaken for the original target.
    pub async fn destroy_dataset(&self, name: &str, recursive: bool) -> ZfsResult<()> {
        self.destroy_dataset_with_guid(name, recursive, None).await
    }

    /// Destroy a dataset, binding the operation to the GUID the caller saw.
    ///
    /// The API captures the GUID from its dataset listing and passes it here;
    /// a mismatch is a conflict, not a destroy of whatever now carries the
    /// name.
    pub async fn destroy_dataset_with_guid(
        &self,
        name: &str,
        recursive: bool,
        expected_guid: Option<&str>,
    ) -> ZfsResult<()> {
        validate_dataset_path(name)?;
        let _guards = self.lock_dataset_chain(name).await;

        // A volume and a filesystem can share a name; only the filesystem API
        // may destroy a filesystem, and only `/api/zvols` may destroy a volume.
        // The same read returns the GUID, so the expected generation is
        // verified before the first destructive command.
        let Some((kind, guid)) = self.dataset_identity(name).await? else {
            return Ok(());
        };
        match kind.as_str() {
            "volume" => {
                return Err(conflict!(
                    "{name} is a zvol; block volumes are only deletable through /api/zvols"
                ))
            }
            "filesystem" => {}
            other => return Err(conflict!("{name} is a {other}, not a filesystem dataset")),
        }
        if let Some(expected) = expected_guid {
            if guid != expected {
                return Err(conflict!(
                    "dataset {name} changed before the destroy (GUID {guid} != expected {expected}); retry the request"
                ));
            }
        }

        let mut argv: Vec<String> = vec!["destroy".into()];
        if recursive {
            argv.push("-r".into());
        }
        argv.push(name.to_string());

        let mut result = self.host_exec(ZFS_BIN, &argv).await;
        let err = match result {
            Ok(_) => return Ok(()),
            Err(ref e) => e.clone(),
        };
        if !is_busy_error(&err.output) {
            return Err(ZfsError::Other(format!(
                "destroying dataset: {}: {}",
                err.output.trim(),
                err.message
            )));
        }

        // Capture the state only once the ladder is needed. Nothing has been
        // changed yet, so this is the state to restore on failure.
        let Some(state) = self.dataset_snapshot(name).await? else {
            return Ok(());
        };
        if let Some(expected) = expected_guid {
            if state.guid != expected {
                return Err(conflict!(
                    "dataset {name} changed while it was being destroyed (GUID {} != expected {}); retry the request",
                    state.guid,
                    expected
                ));
            }
        }

        // Rung 1: `zfs unmount -f` releases a mount a dead namespace still
        // tracks.
        tracing::warn!("dataset {} is busy; forcing an unmount and retrying", name);
        let unmount = self
            .host_exec(ZFS_BIN, &strings(&["unmount", "-f", name]))
            .await;
        match unmount {
            Ok(_) => {
                self.ensure_dataset_unchanged(name, &state).await?;
                result = self.host_exec(ZFS_BIN, &argv).await;
                if result.is_ok() {
                    return Ok(());
                }
            }
            Err(unmount_err) => {
                if !unmount_err
                    .output
                    .to_ascii_lowercase()
                    .contains("not currently mounted")
                {
                    let restore = self.restore_dataset_state(name, &state).await;
                    return Err(invalid!(
                        "destroying dataset: it is busy ({}) and the forced unmount also failed: {}: {}{}",
                        err.output.trim(),
                        unmount_err.output.trim(),
                        unmount_err.message,
                        restore_note(restore)
                    ));
                }
            }
        }

        if let Err(retry_err) = &result {
            if !is_busy_error(&retry_err.output) {
                let restore = self.restore_dataset_state(name, &state).await;
                return Err(ZfsError::Other(format!(
                    "destroying dataset after the forced unmount: {}: {}{}",
                    retry_err.output.trim(),
                    retry_err.message,
                    restore_note(restore)
                )));
            }
        }

        // Rung 2: clear the recorded mountpoint and retry once more.
        tracing::warn!(
            "dataset {} is still busy with no live mount; clearing its mountpoint and retrying",
            name
        );
        self.ensure_dataset_unchanged(name, &state).await?;
        let prop = self
            .host_exec(
                ZFS_BIN,
                &strings(&["set", "mountpoint=none", "canmount=off", name]),
            )
            .await;
        if let Err(prop_err) = prop {
            let restore = self.restore_dataset_state(name, &state).await;
            return Err(invalid!(
                "destroying dataset: it is busy with no live mount ({}) and clearing the mountpoint also failed: {}: {}{}",
                err.output.trim(),
                prop_err.output.trim(),
                prop_err.message,
                restore_note(restore)
            ));
        }

        match self.host_exec(ZFS_BIN, &argv).await {
            Ok(_) => Ok(()),
            Err(retry_err) => {
                let restore = self.restore_dataset_state(name, &state).await;
                if is_busy_error(&retry_err.output) {
                    Err(conflict!(
                        "dataset {name} is busy with mounted=no, no snapshots, children or holds ({}). This is the openzfs leaked-reference case that needs a pool export/import (the agent does not export, as that would take the shares offline){}",
                        retry_err.output.trim(),
                        restore_note(restore)
                    ))
                } else {
                    Err(ZfsError::Other(format!(
                        "destroying dataset after clearing its mountpoint: {}: {}{}",
                        retry_err.output.trim(),
                        retry_err.message,
                        restore_note(restore)
                    )))
                }
            }
        }
    }

    /// `zfs list -o type,guid` for one path. `None` means the path does not
    /// exist (or the host could not report it, which a destroy treats as
    /// absent).
    async fn dataset_identity(&self, name: &str) -> ZfsResult<Option<(String, String)>> {
        match self
            .host_exec(ZFS_BIN, &strings(&["list", "-H", "-o", "type,guid", name]))
            .await
        {
            Ok(out) => {
                let line = out.trim();
                if line.is_empty() {
                    return Ok(None);
                }
                let (kind, guid) = line.split_once('\t').unwrap_or((line, ""));
                Ok(Some((kind.trim().to_string(), guid.trim().to_string())))
            }
            Err(e) => {
                if e.output.to_ascii_lowercase().contains("does not exist") {
                    Ok(None)
                } else {
                    Err(ZfsError::Other(format!(
                        "checking the type of {name}: {}: {}",
                        e.output.trim(),
                        e.message
                    )))
                }
            }
        }
    }

    /// The mount state a failed destroy must restore.
    async fn dataset_snapshot(&self, name: &str) -> ZfsResult<Option<DatasetSnapshot>> {
        let out = match self
            .host_exec(
                ZFS_BIN,
                &strings(&[
                    "get",
                    "-H",
                    "-o",
                    "property,value",
                    "mountpoint,canmount,mounted,guid,createtxg",
                    name,
                ]),
            )
            .await
        {
            Ok(out) => out,
            Err(e) => {
                if e.output.to_ascii_lowercase().contains("does not exist") {
                    return Ok(None);
                }
                return Err(ZfsError::Other(format!(
                    "reading the state of {name}: {}: {}",
                    e.output.trim(),
                    e.message
                )));
            }
        };
        let mut mountpoint = None;
        let mut canmount = None;
        let mut mounted = false;
        let mut guid = String::new();
        let mut createtxg = String::new();
        for line in out.lines() {
            let Some((key, value)) = line.split_once('\t') else {
                continue;
            };
            match key.trim() {
                "mountpoint" => mountpoint = Some(value.trim().to_string()),
                "canmount" => canmount = Some(value.trim().to_string()),
                "mounted" => mounted = value.trim() == "yes",
                "guid" => guid = value.trim().to_string(),
                "createtxg" => createtxg = value.trim().to_string(),
                _ => {}
            }
        }
        let (Some(mountpoint), Some(canmount)) = (mountpoint, canmount) else {
            return Ok(None);
        };
        Ok(Some(DatasetSnapshot {
            mountpoint,
            canmount,
            mounted,
            guid,
            createtxg,
        }))
    }

    /// Refuse a retry when the dataset was replaced under the same name.
    async fn ensure_dataset_unchanged(
        &self,
        name: &str,
        before: &DatasetSnapshot,
    ) -> ZfsResult<()> {
        let Some(now) = self.dataset_snapshot(name).await? else {
            return Err(conflict!(
                "dataset {name} disappeared while it was being destroyed"
            ));
        };
        if now.guid != before.guid || now.createtxg != before.createtxg {
            return Err(conflict!(
                "dataset {name} changed while it was being destroyed; retry the request"
            ));
        }
        Ok(())
    }

    /// Put `mountpoint`/`canmount` back and remount if the destroy ladder took
    /// the dataset offline. Best effort: the caller reports the outcome.
    async fn restore_dataset_state(
        &self,
        name: &str,
        state: &DatasetSnapshot,
    ) -> Result<(), String> {
        let mountpoint = format!("mountpoint={}", state.mountpoint);
        let canmount = format!("canmount={}", state.canmount);
        self.host_exec(ZFS_BIN, &strings(&["set", &mountpoint, &canmount, name]))
            .await
            .map_err(|e| {
                format!(
                    "restoring mountpoint/canmount: {}: {}",
                    e.output.trim(),
                    e.message
                )
            })?;
        if state.mounted && state.canmount != "off" {
            match self.host_exec(ZFS_BIN, &strings(&["mount", name])).await {
                Ok(_) => {}
                Err(e) => {
                    let lower = e.output.to_ascii_lowercase();
                    if !lower.contains("already mounted")
                        && !lower.contains("filesystem is already mounted")
                    {
                        return Err(format!(
                            "restoring the mount: {}: {}",
                            e.output.trim(),
                            e.message
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// Create a snapshot.
    pub async fn snapshot(&self, dataset: &str, snap_name: &str) -> ZfsResult<()> {
        self.snapshot_with(dataset, snap_name, false).await
    }

    /// Create a snapshot, optionally recursing into child datasets
    /// (`zfs snapshot -r`). A recursive snapshot is what a scheduled snapshot
    /// task wants: one consistent point for the dataset and everything under it.
    pub async fn snapshot_with(
        &self,
        dataset: &str,
        snap_name: &str,
        recursive: bool,
    ) -> ZfsResult<()> {
        self.snapshot_with_schedule(dataset, snap_name, recursive, None)
            .await
    }

    /// Create a snapshot and, atomically in the same `zfs snapshot` call,
    /// record the owning storage schedule (`-o user:naslos:schedule=<id>`).
    /// The mutation lock makes a concurrent rollback's newer-snapshot pre-check
    /// and its `zfs rollback` ordered against this write (FR-STO-19).
    pub async fn snapshot_with_schedule(
        &self,
        dataset: &str,
        snap_name: &str,
        recursive: bool,
        schedule: Option<&str>,
    ) -> ZfsResult<()> {
        validate_dataset_path(dataset)?;
        super::backup::validate_snapshot_name(snap_name)?;
        if let Some(schedule) = schedule {
            validate_schedule_id(schedule)?;
        }
        let _guards = self.lock_dataset_chain(dataset).await;
        let name = format!("{dataset}@{snap_name}");
        let mut argv = vec!["snapshot".to_string()];
        if recursive {
            argv.push("-r".to_string());
        }
        if let Some(schedule) = schedule {
            argv.push("-o".to_string());
            argv.push(format!("{SNAPSHOT_SCHEDULE_PROPERTY}={schedule}"));
        }
        argv.push(name);
        match self.host_exec(ZFS_BIN, &argv).await {
            Ok(_) => Ok(()),
            Err(e) => Err(ZfsError::Other(format!(
                "creating snapshot: {}: {}",
                e.output, e.message
            ))),
        }
    }

    /// Destroy one snapshot (`zfs destroy dataset@snap`).
    ///
    /// A snapshot with a hold or a clone is refused before the command line is
    /// built: ZFS would otherwise fail with a terse message, and destroying a
    /// held snapshot would silently drop the holder's recovery point
    /// (FR-STO-20).
    pub async fn destroy_snapshot(&self, dataset: &str, snap_name: &str) -> ZfsResult<()> {
        validate_dataset_path(dataset)?;
        super::backup::validate_snapshot_name(snap_name)?;
        let _guards = self.lock_dataset_chain(dataset).await;
        let name = format!("{dataset}@{snap_name}");
        if let Some(reason) = self.snapshot_destroy_blocker(&name).await? {
            return Err(conflict!(
                "snapshot {name} cannot be destroyed: {reason}. Release the hold or promote/destroy the clone first"
            ));
        }
        match self.host_exec(ZFS_BIN, &strings(&["destroy", &name])).await {
            Ok(_) => Ok(()),
            Err(e) => Err(ZfsError::Other(format!(
                "destroying snapshot {name}: {}: {}",
                e.output, e.message
            ))),
        }
    }

    /// Why a snapshot cannot be destroyed, when a hold or clone exists.
    async fn snapshot_destroy_blocker(&self, path: &str) -> ZfsResult<Option<String>> {
        let holds = self.snapshot_holds(path).await?;
        if !holds.is_empty() {
            return Ok(Some(format!("it is held ({})", holds.join(", "))));
        }
        let clones = self.snapshot_clones(path).await?;
        if !clones.is_empty() {
            return Ok(Some(format!("it has clone(s) ({})", clones.join(", "))));
        }
        Ok(None)
    }

    /// Hold tags on one snapshot, sorted. `zfs holds` accepts snapshots only,
    /// so the caller must pass `dataset@snap`; arguments are never a bare
    /// filesystem.
    async fn snapshot_holds(&self, path: &str) -> ZfsResult<Vec<String>> {
        let out = match self
            .host_exec(ZFS_BIN, &strings(&["holds", "-H", path]))
            .await
        {
            Ok(out) => out,
            Err(e) => {
                if e.output.to_ascii_lowercase().contains("does not exist") {
                    return Ok(Vec::new());
                }
                return Err(ZfsError::Other(format!(
                    "listing holds on {path}: {}: {}",
                    e.output.trim(),
                    e.message
                )));
            }
        };
        let mut holds: Vec<String> = out
            .lines()
            .filter_map(parse_hold_line)
            .filter(|(held, _)| held == path)
            .map(|(_, tag)| tag)
            .collect();
        holds.sort();
        holds.dedup();
        Ok(holds)
    }

    /// The clone datasets of one snapshot (`zfs get clones`), sorted.
    async fn snapshot_clones(&self, path: &str) -> ZfsResult<Vec<String>> {
        let out = match self
            .host_exec(
                ZFS_BIN,
                &strings(&["get", "-H", "-o", "value", "clones", path]),
            )
            .await
        {
            Ok(out) => out,
            Err(e) => {
                if e.output.to_ascii_lowercase().contains("does not exist") {
                    return Ok(Vec::new());
                }
                return Err(ZfsError::Other(format!(
                    "reading the clones of {path}: {}: {}",
                    e.output.trim(),
                    e.message
                )));
            }
        };
        let mut clones: Vec<String> = out
            .trim()
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty() && *value != "-" && *value != "none")
            .map(str::to_string)
            .collect();
        clones.sort();
        clones.dedup();
        Ok(clones)
    }

    /// Hold a snapshot (`zfs hold <tag> dataset@snap`). The tag is validated
    /// so it can never look like an option.
    pub async fn hold_snapshot(&self, dataset: &str, snap_name: &str, tag: &str) -> ZfsResult<()> {
        validate_dataset_path(dataset)?;
        super::backup::validate_snapshot_name(snap_name)?;
        validate_hold_tag(tag)?;
        let name = format!("{dataset}@{snap_name}");
        match self
            .host_exec(ZFS_BIN, &strings(&["hold", tag, &name]))
            .await
        {
            Ok(_) => Ok(()),
            Err(e) => Err(ZfsError::Other(format!(
                "holding snapshot {name}: {}: {}",
                e.output, e.message
            ))),
        }
    }

    /// Release a hold (`zfs release <tag> dataset@snap`).
    pub async fn release_snapshot(
        &self,
        dataset: &str,
        snap_name: &str,
        tag: &str,
    ) -> ZfsResult<()> {
        validate_dataset_path(dataset)?;
        super::backup::validate_snapshot_name(snap_name)?;
        validate_hold_tag(tag)?;
        let name = format!("{dataset}@{snap_name}");
        match self
            .host_exec(ZFS_BIN, &strings(&["release", tag, &name]))
            .await
        {
            Ok(_) => Ok(()),
            Err(e) => Err(ZfsError::Other(format!(
                "releasing snapshot {name}: {}: {}",
                e.output, e.message
            ))),
        }
    }

    /// Clone a snapshot to a new dataset in the same pool (`zfs clone`).
    pub async fn clone_snapshot(
        &self,
        dataset: &str,
        snap_name: &str,
        target: &str,
    ) -> ZfsResult<()> {
        validate_dataset_path(dataset)?;
        super::backup::validate_snapshot_name(snap_name)?;
        validate_new_dataset_path(target)?;
        let source_pool = dataset.split('/').next().unwrap_or_default();
        let target_pool = target.split('/').next().unwrap_or_default();
        if source_pool != target_pool {
            return Err(invalid!(
                "clone target {:?} must be in the same pool as {dataset:?}",
                target
            ));
        }
        let _guards = self.lock_dataset_chain(target).await;
        let path = format!("{dataset}@{snap_name}");
        match self
            .host_exec(ZFS_BIN, &strings(&["clone", &path, target]))
            .await
        {
            Ok(_) => Ok(()),
            Err(e) => Err(ZfsError::Other(format!(
                "cloning {path} to {target}: {}: {}",
                e.output, e.message
            ))),
        }
    }

    /// Promote a clone (`zfs promote <dataset>`) so it no longer depends on the
    /// origin snapshot.
    pub async fn promote_dataset(&self, dataset: &str) -> ZfsResult<()> {
        validate_dataset_path(dataset)?;
        let _guards = self.lock_dataset_chain(dataset).await;
        let out = self
            .host_exec(
                ZFS_BIN,
                &strings(&["list", "-H", "-o", "origin,encryption", dataset]),
            )
            .await
            .map_err(|e| {
                ZfsError::Other(format!(
                    "reading the clone origin of {dataset}: {}: {}",
                    e.output.trim(),
                    e.message
                ))
            })?;
        let mut fields = out.trim().split('\t');
        let origin = fields.next().unwrap_or("-");
        let encryption = fields.next().unwrap_or("-");
        if origin.is_empty() || origin == "-" {
            return Err(conflict!(
                "dataset {dataset} is not a clone; only a dataset created by `clone` can be promoted"
            ));
        }
        if !encryption.is_empty() && encryption != "-" && encryption != "off" {
            return Err(conflict!(
                "dataset {dataset} is encrypted; promoting it would move the encryption root before the key Secret can be migrated, so the agent refuses"
            ));
        }
        match self
            .host_exec(ZFS_BIN, &strings(&["promote", dataset]))
            .await
        {
            Ok(_) => Ok(()),
            Err(e) => Err(ZfsError::Other(format!(
                "promoting {dataset}: {}: {}",
                e.output, e.message
            ))),
        }
    }

    /// Set the editable dataset properties in one `zfs set` transaction.
    /// Arguments are sorted for a deterministic, testable command line.
    pub async fn set_dataset_properties(
        &self,
        dataset: &str,
        options: &std::collections::HashMap<String, String>,
    ) -> ZfsResult<()> {
        validate_dataset_path(dataset)?;
        validate_dataset_update_options(options)?;
        let _guards = self.lock_dataset_chain(dataset).await;
        let mut pairs: Vec<(&String, &String)> = options.iter().collect();
        pairs.sort_by(|a, b| a.0.cmp(b.0));
        let mut argv = vec!["set".to_string()];
        for (key, value) in pairs {
            argv.push(format!("{key}={}", normalize_update_value(key, value)));
        }
        argv.push(dataset.to_string());
        match self.host_exec(ZFS_BIN, &argv).await {
            Ok(_) => Ok(()),
            Err(e) => Err(ZfsError::Other(format!(
                "setting dataset properties on {dataset}: {}: {}",
                e.output.trim(),
                e.message
            ))),
        }
    }

    /// A dataset's own snapshots with exact sizes, holds, clone and schedule
    /// ownership. Ordered oldest first (FR-STO-18/19).
    pub async fn snapshot_details(&self, dataset: &str) -> ZfsResult<Vec<SnapshotDetail>> {
        validate_dataset_path(dataset)?;
        let out = match self
            .host_exec(
                ZFS_BIN,
                &strings(&[
                    "list",
                    "-H",
                    "-p",
                    "-t",
                    "snapshot",
                    "-o",
                    "name,creation,createtxg,used,refer,clones,user:naslos:schedule,userrefs",
                    "-s",
                    "creation",
                    dataset,
                ]),
            )
            .await
        {
            Ok(out) => out,
            Err(e) => return Err(ZfsError::Other(format!("listing snapshots: {}", e.message))),
        };

        // `creation` is second-granular; `createtxg` is the exact transaction
        // order, so sort by it in Rust after a stable `zfs list` read.
        let mut rows: Vec<(i64, SnapshotDetail)> = Vec::new();
        let mut held_paths: Vec<String> = Vec::new();
        for line in out
            .lines()
            .map(str::trim_end)
            .filter(|line| !line.is_empty())
        {
            let fields: Vec<&str> = line.split('\t').collect();
            if fields.len() < 8 {
                continue;
            }
            let path = fields[0].to_string();
            let name = path
                .split_once('@')
                .map(|(_, snap)| snap.to_string())
                .unwrap_or_else(|| path.clone());
            let schedule = fields[6].trim();
            let schedule = if schedule == "-" { "" } else { schedule };
            let clones: Vec<String> = fields[5]
                .trim()
                .split(',')
                .map(str::trim)
                .filter(|value| !value.is_empty() && *value != "-" && *value != "none")
                .map(str::to_string)
                .collect();
            // Fail closed: only a parseable `0` proves there is no hold to
            // query. An unexpected value (`-`, empty, garbage) queries holds.
            if fields[7].trim().parse::<i64>().ok() != Some(0) {
                held_paths.push(path.clone());
            }
            let createtxg = fields[2].trim().parse().unwrap_or(0);
            rows.push((
                createtxg,
                SnapshotDetail {
                    name,
                    path,
                    creation: fields[1].trim().parse().unwrap_or(0),
                    used_bytes: fields[3].trim().parse().unwrap_or(0),
                    referenced_bytes: fields[4].trim().parse().unwrap_or(0),
                    holds: Vec::new(),
                    schedule: schedule.to_string(),
                    schedule_owned: !schedule.is_empty(),
                    clones,
                },
            ));
        }
        rows.sort_by_key(|(txg, _)| *txg);
        let mut details: Vec<SnapshotDetail> = rows.into_iter().map(|(_, detail)| detail).collect();

        if details.is_empty() {
            return Ok(details);
        }

        // Holds are not a ZFS property. `zfs holds` accepts snapshots only
        // (never a filesystem), so pass explicit `dataset@snap` argv elements,
        // only for snapshots whose `userrefs` count is non-zero, and chunk the
        // list to keep the argv bounded. `-H` gives tab-separated
        // `name\ttag\ttimestamp`, preserving tags that contain spaces.
        for chunk in held_paths.chunks(100) {
            let mut argv = vec!["holds".to_string(), "-H".to_string()];
            argv.extend(chunk.iter().cloned());
            let out = self.host_exec(ZFS_BIN, &argv).await.map_err(|e| {
                ZfsError::Other(format!(
                    "listing holds for {}: {}: {}",
                    chunk.join(", "),
                    e.output.trim(),
                    e.message
                ))
            })?;
            for line in out.lines() {
                let Some((path, tag)) = parse_hold_line(line) else {
                    continue;
                };
                if let Some(detail) = details.iter_mut().find(|detail| detail.path == path) {
                    detail.holds.push(tag);
                }
            }
        }
        for detail in &mut details {
            detail.holds.sort();
            detail.holds.dedup();
        }
        Ok(details)
    }

    /// Every snapshot path under a dataset (`pool/ds@snap`, including child
    /// datasets) in creation order, for retention planning.
    pub async fn snapshot_paths(&self, dataset: &str) -> ZfsResult<Vec<String>> {
        validate_dataset_path(dataset)?;
        let out = match self
            .host_exec(
                ZFS_BIN,
                &strings(&[
                    "list", "-H", "-t", "snapshot", "-o", "name", "-s", "creation", "-r", dataset,
                ]),
            )
            .await
        {
            Ok(out) => out,
            Err(e) => return Err(ZfsError::Other(format!("listing snapshots: {}", e.message))),
        };
        Ok(out
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect())
    }

    /// List a dataset's snapshots (names without the `dataset@` prefix).
    pub async fn snapshots(&self, dataset: &str) -> ZfsResult<Vec<String>> {
        validate_dataset_path(dataset)?;
        let out = match self
            .host_exec(
                ZFS_BIN,
                &strings(&["list", "-H", "-t", "snapshot", "-o", "name", "-r", dataset]),
            )
            .await
        {
            Ok(out) => out,
            Err(e) => return Err(ZfsError::Other(format!("listing snapshots: {}", e.message))),
        };

        let prefix = format!("{dataset}@");
        let mut snaps = Vec::new();
        for line in out.trim().split('\n') {
            if !line.is_empty() {
                snaps.push(line.strip_prefix(&prefix).unwrap_or(line).to_string());
            }
        }
        Ok(snaps)
    }

    /// Every snapshot under a dataset (including child datasets) with the
    /// schedule that owns it. The property is unset (`-` in `zfs list`) for
    /// user snapshots and for anything not created by the scheduler.
    ///
    /// The property name is a constant and the value comes from `zfs list`, so
    /// this path cannot be used to read arbitrary ZFS properties.
    pub async fn snapshot_schedules(&self, dataset: &str) -> ZfsResult<Vec<SnapshotSchedule>> {
        validate_dataset_path(dataset)?;
        let out = match self
            .host_exec(
                ZFS_BIN,
                &strings(&[
                    "list",
                    "-H",
                    "-t",
                    "snapshot",
                    "-o",
                    &format!("name,{SNAPSHOT_SCHEDULE_PROPERTY}"),
                    "-s",
                    "creation",
                    "-r",
                    dataset,
                ]),
            )
            .await
        {
            Ok(out) => out,
            Err(e) => return Err(ZfsError::Other(format!("listing snapshots: {}", e.message))),
        };

        Ok(out
            .lines()
            .map(str::trim_end)
            .filter(|line| !line.is_empty())
            .map(|line| {
                let (path, schedule) = match line.split_once('\t') {
                    Some((path, schedule)) => (path, schedule.trim()),
                    None => (line, ""),
                };
                SnapshotSchedule {
                    path: path.to_string(),
                    schedule: if schedule == "-" {
                        String::new()
                    } else {
                        schedule.to_string()
                    },
                }
            })
            .collect())
    }

    /// Record which schedule owns a snapshot (`zfs set
    /// user:naslos:schedule=<id>`), on the dataset itself or, for a recursive
    /// snapshot, on every descendant snapshot carrying the same name.
    pub async fn set_snapshot_schedule(
        &self,
        dataset: &str,
        snap_name: &str,
        schedule: &str,
        recursive: bool,
    ) -> ZfsResult<()> {
        validate_dataset_path(dataset)?;
        super::backup::validate_snapshot_name(snap_name)?;
        validate_schedule_id(schedule)?;
        let _guards = self.lock_dataset_chain(dataset).await;
        let property = format!("{SNAPSHOT_SCHEDULE_PROPERTY}={schedule}");

        if !recursive {
            return self
                .set_snapshot_property(&format!("{dataset}@{snap_name}"), &property)
                .await;
        }

        // `zfs set -r` walks dataset descendants, not snapshots, so collect the
        // recursive snapshot's own paths and tag each one. The paths come from
        // `zfs list`, but are validated again before reaching argv.
        let out = match self
            .host_exec(
                ZFS_BIN,
                &strings(&["list", "-H", "-t", "snapshot", "-o", "name", "-r", dataset]),
            )
            .await
        {
            Ok(out) => out,
            Err(e) => {
                return Err(ZfsError::Other(format!(
                    "listing recursive snapshots: {}",
                    e.message
                )))
            }
        };

        let root = format!("{dataset}@{snap_name}");
        let child_prefix = format!("{dataset}/");
        let snap_suffix = format!("@{snap_name}");
        let mut targets: Vec<&str> = out
            .lines()
            .map(str::trim)
            .filter(|path| {
                *path == root || (path.starts_with(&child_prefix) && path.ends_with(&snap_suffix))
            })
            .collect();
        if targets.is_empty() {
            targets.push(&root);
        }

        for path in targets {
            let Some((owner, name)) = path.split_once('@') else {
                return Err(invalid!("invalid snapshot path {:?}", path));
            };
            validate_dataset_path(owner)?;
            super::backup::validate_snapshot_name(name)?;
            self.set_snapshot_property(path, &property).await?;
        }
        Ok(())
    }

    async fn set_snapshot_property(&self, path: &str, property: &str) -> ZfsResult<()> {
        match self
            .host_exec(ZFS_BIN, &strings(&["set", property, path]))
            .await
        {
            Ok(_) => Ok(()),
            Err(e) => Err(ZfsError::Other(format!(
                "setting snapshot schedule on {path}: {}: {}",
                e.output.trim(),
                e.message
            ))),
        }
    }

    /// Roll a dataset back to one of its snapshots (FR-STO-19).
    ///
    /// `destroy_newer` selects the old `zfs rollback -r` behaviour (the VM and
    /// Buddy recovery paths keep it). Without it, a rollback that would delete
    /// any newer snapshot is refused and lists them. Either way, a newer
    /// snapshot that is schedule-owned, held or cloned is never destroyed
    /// silently: the request is refused with the protected snapshots named.
    /// A rollback that needs no deletion uses plain `zfs rollback`.
    pub async fn rollback(
        &self,
        dataset: &str,
        snap_name: &str,
        destroy_newer: bool,
    ) -> ZfsResult<()> {
        validate_dataset_path(dataset)?;
        super::backup::validate_snapshot_name(snap_name)?;
        let _guards = self.lock_dataset_chain(dataset).await;
        let name = format!("{dataset}@{snap_name}");

        let details = self.snapshot_details(dataset).await?;
        let Some(index) = details.iter().position(|detail| detail.name == snap_name) else {
            return Err(invalid!("snapshot {name} does not exist"));
        };
        let newer: Vec<&SnapshotDetail> = details.iter().skip(index + 1).collect();
        let protected: Vec<String> = newer
            .iter()
            .filter(|detail| {
                detail.schedule_owned || !detail.holds.is_empty() || !detail.clones.is_empty()
            })
            .map(|detail| detail.path.clone())
            .collect();
        if !protected.is_empty() {
            return Err(conflict!(
                "rolling back to {name} would destroy newer snapshots that are schedule-owned, held or cloned: {}; release the holds, remove the schedule or promote/destroy the clones first",
                protected.join(", ")
            ));
        }
        if !newer.is_empty() && !destroy_newer {
            let names: Vec<String> = newer.iter().map(|detail| detail.path.clone()).collect();
            return Err(conflict!(
                "rolling back to {name} would destroy {} newer snapshot(s): {}; retry with destroyNewer:true to confirm",
                names.len(),
                names.join(", ")
            ));
        }

        let argv = if destroy_newer {
            strings(&["rollback", "-r", &name])
        } else {
            strings(&["rollback", &name])
        };
        match self.host_exec(ZFS_BIN, &argv).await {
            Ok(_) => Ok(()),
            Err(e) => Err(ZfsError::Other(format!(
                "rolling back to {name}: {}: {}",
                e.output, e.message
            ))),
        }
    }
}

/// Normalise `zfs list`'s `-` placeholder for unencrypted datasets.
pub(crate) fn normalise_keystatus(value: &str) -> String {
    let value = value.trim();
    if value.is_empty() || value == "-" {
        "none".to_string()
    } else {
        value.to_string()
    }
}

/// Normalise `zfs list`'s `-` placeholder for an unencrypted encryption root.
pub(crate) fn normalise_encryption_root(value: &str) -> String {
    let value = value.trim();
    if value == "-" {
        String::new()
    } else {
        value.to_string()
    }
}

/// Parse an exact-byte `zfs list -p` property value. `none`, `-`, an empty
/// field and an unparseable number all mean "no value" (`None`), so a missing
/// quota never becomes a zero-byte alert.
pub(crate) fn parse_optional_bytes(value: Option<&str>) -> Option<u64> {
    let value = value?.trim();
    if value.is_empty() || value == "-" || value == "none" || value == "0" {
        return None;
    }
    value.parse::<u64>().ok().filter(|n| *n > 0)
}

/// The stale-mount "dataset is busy" signature that a forced unmount can clear.
pub fn is_busy_error(out: &str) -> bool {
    let lower = out.to_ascii_lowercase();
    lower.contains("dataset is busy")
        || (lower.contains("cannot destroy") && lower.contains("busy"))
}

/// Build `Vec<String>` from `&str` items.
pub(crate) fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zfs::runner::{RunError, Runner};
    use async_trait::async_trait;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// A runner that records every argv and answers commands from a per-binary
    /// queue, so the tests pin the exact command line without a host.
    #[derive(Default)]
    struct ScriptedRunner {
        calls: Mutex<Vec<(String, Vec<String>)>>,
        responses: Mutex<HashMap<String, Vec<Result<String, RunError>>>>,
    }

    impl ScriptedRunner {
        fn new(responses: Vec<(&str, Result<String, RunError>)>) -> Self {
            let mut map: HashMap<String, Vec<Result<String, RunError>>> = HashMap::new();
            for (key, response) in responses {
                map.entry(key.to_string()).or_default().push(response);
            }
            Self {
                calls: Mutex::new(Vec::new()),
                responses: Mutex::new(map),
            }
        }

        fn calls(&self) -> Vec<(String, Vec<String>)> {
            self.calls.lock().unwrap().clone()
        }

        fn command_lines(&self) -> Vec<String> {
            self.calls()
                .into_iter()
                .map(|(bin, args)| format!("{bin} {}", args.join(" ")))
                .collect()
        }
    }

    #[async_trait]
    impl Runner for ScriptedRunner {
        async fn run(&self, bin: &str, args: &[String]) -> Result<String, RunError> {
            self.calls
                .lock()
                .unwrap()
                .push((bin.to_string(), args.to_vec()));
            let key = args.first().map(String::as_str).unwrap_or_default();
            let mut responses = self.responses.lock().unwrap();
            if let Some(queue) = responses.get_mut(key) {
                if !queue.is_empty() {
                    return queue.remove(0);
                }
            }
            Ok(String::new())
        }
    }

    fn client(runner: std::sync::Arc<ScriptedRunner>) -> ZfsClient {
        ZfsClient::new(runner, "/host")
    }

    fn snapshot_listing(rows: &[&str]) -> String {
        rows.join("\n")
    }

    #[test]
    fn optional_bytes_parse_none_and_exact_values() {
        assert_eq!(parse_optional_bytes(Some("1073741824")), Some(1 << 30));
        assert_eq!(parse_optional_bytes(Some("0")), None);
        assert_eq!(parse_optional_bytes(Some("-")), None);
        assert_eq!(parse_optional_bytes(Some("none")), None);
        assert_eq!(parse_optional_bytes(Some("")), None);
        assert_eq!(parse_optional_bytes(Some("abc")), None);
        assert_eq!(parse_optional_bytes(None), None);
    }

    #[test]
    fn special_small_blocks_must_be_a_power_of_two() {
        for ok in ["0", "none", "512", "4K", "32K", "1M"] {
            validate_special_small_blocks(ok).unwrap_or_else(|e| panic!("{ok}: {e}"));
        }
        for bad in ["3", "500", "48K", "2M", "32k", "-1", "1.5K", "abc"] {
            assert!(
                validate_special_small_blocks(bad).is_err(),
                "{bad} must be refused"
            );
        }
    }

    #[test]
    fn special_small_blocks_is_an_allowed_dataset_option() {
        let mut options = std::collections::HashMap::new();
        options.insert("special_small_blocks".to_string(), "32K".to_string());
        validate_dataset_options(&options).expect("special_small_blocks is allowed");
    }

    #[test]
    fn existing_dataset_path_allows_leading_dot() {
        assert!(validate_dataset_path("Data/.system").is_ok());
        assert!(validate_dataset_path("Data/.system/configs-ae32c386").is_ok());
        assert!(validate_dataset_path("Data/../etc").is_err());
        assert!(validate_dataset_path("Data/..").is_err());
        assert!(validate_dataset_path("/Data/x").is_err());
        assert!(validate_dataset_path("Data/x@snap").is_err());
    }

    #[test]
    fn new_dataset_path_keeps_strict_charset() {
        assert!(validate_new_dataset_path("Data/media").is_ok());
        assert!(validate_new_dataset_path("Data/.system").is_err());
        assert!(validate_new_dataset_path("Data/.system/configs").is_err());
    }
    #[test]
    fn dataset_validation_matches_shared_fixture() {
        for line in include_str!("../../../testdata/dataset_names.txt").lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut parts = line.split('|');
            let kind = parts.next().expect("kind");
            let name = parts.next().expect("name");
            let expected = parts.next().expect("ok/err") == "ok";
            let actual = match kind {
                "strict" => validate_dataset_name(name).is_ok(),
                "path" => validate_dataset_path(name).is_ok(),
                other => panic!("unknown fixture kind {other}"),
            };
            assert_eq!(actual, expected, "for {kind} {name}");
        }
        assert!(validate_dataset_name(&"a".repeat(201)).is_err());
    }

    #[test]
    fn encryption_options_are_validated() {
        let raw = std::collections::HashMap::from([
            ("encryption".to_string(), "aes-256-gcm".to_string()),
            ("keyformat".to_string(), "raw".to_string()),
        ]);
        validate_dataset_options(&raw).expect("raw-key encryption is accepted");

        let passphrase = std::collections::HashMap::from([
            ("encryption".to_string(), "aes-256-gcm".to_string()),
            ("keyformat".to_string(), "passphrase".to_string()),
        ]);
        validate_dataset_options(&passphrase).expect("passphrase-keyed encryption is accepted");

        for (key, value) in [
            ("encryption", "rot13"),
            ("keyformat", "raw"),
            ("keylocation", "prompt"),
        ] {
            let options = std::collections::HashMap::from([(key.to_string(), value.to_string())]);
            let err = validate_dataset_options(&options).unwrap_err();
            assert!(err.is_validation(), "{key}: {err:?}");
        }
    }

    #[test]
    fn key_material_is_never_a_dataset_option() {
        for key in ["key", "passphrase", "encryption_key"] {
            let options =
                std::collections::HashMap::from([(key.to_string(), "secret".to_string())]);
            let err = validate_dataset_options(&options).unwrap_err();
            assert!(
                err.to_string().contains("unsupported dataset option"),
                "{key}: {err}"
            );
            assert!(
                !err.to_string().contains("secret"),
                "the error echoed the value: {err}"
            );
        }
    }

    #[test]
    fn update_options_are_allowlisted_and_validated() {
        for (key, value) in [
            ("compression", "lz4"),
            ("recordsize", "1M"),
            ("atime", "on"),
            ("quota", "none"),
            ("refquota", "500G"),
            ("reservation", "10G"),
            ("special_small_blocks", "32K"),
            ("snapdir", "hidden"),
        ] {
            let options = HashMap::from([(key.to_string(), value.to_string())]);
            validate_dataset_update_options(&options).unwrap_or_else(|e| panic!("{key}: {e}"));
        }

        for (key, value) in [
            ("mountpoint", "/"),
            ("encryption", "aes-256-gcm"),
            ("recordsize", "huge"),
            ("atime", "yes"),
            ("refquota", "lots"),
            ("snapdir", "sometimes"),
            ("special_small_blocks", "3"),
        ] {
            let options = HashMap::from([(key.to_string(), value.to_string())]);
            assert!(
                validate_dataset_update_options(&options).is_err(),
                "{key}={value} must be refused"
            );
        }
        assert!(validate_dataset_update_options(&HashMap::new()).is_err());
    }

    #[tokio::test]
    async fn update_argv_is_sorted_and_argv_only() {
        let runner = std::sync::Arc::new(ScriptedRunner::default());
        let zfs = client(runner.clone());
        let options = HashMap::from([
            ("compression".to_string(), "lz4".to_string()),
            ("quota".to_string(), String::new()),
            ("atime".to_string(), "on".to_string()),
        ]);
        zfs.set_dataset_properties("tank/data", &options)
            .await
            .expect("properties set");
        assert_eq!(
            runner.calls(),
            vec![(
                ZFS_BIN.to_string(),
                strings(&[
                    "set",
                    "atime=on",
                    "compression=lz4",
                    "quota=none",
                    "tank/data"
                ])
            )]
        );
    }

    fn snapshot_rows() -> String {
        snapshot_listing(&[
            "tank/data@s1\t100\t1\t1K\t512\t-\t-\t0",
            "tank/data@s2\t200\t2\t2K\t1K\t-\t-\t0",
        ])
    }

    #[tokio::test]
    async fn ancestor_chain_lock_blocks_recursive_and_descendant_writers() {
        let zfs = client(std::sync::Arc::new(ScriptedRunner::default()));
        let guards = zfs.lock_dataset_chain("tank/data/child").await;
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(50),
                zfs.lock_dataset_mutation("tank/data"),
            )
            .await
            .is_err(),
            "the parent must be locked by the descendant chain"
        );
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(50),
                zfs.lock_dataset_chain("tank"),
            )
            .await
            .is_err(),
            "the recursive root must be locked by the descendant chain"
        );
        drop(guards);
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(50),
                zfs.lock_dataset_mutation("tank/data"),
            )
            .await
            .is_ok(),
            "the lock is released with the chain guards"
        );
    }

    #[tokio::test]
    async fn scheduled_snapshot_tags_atomically_in_one_command() {
        let runner = std::sync::Arc::new(ScriptedRunner::default());
        let zfs = client(runner.clone());
        zfs.snapshot_with_schedule("tank/data", "s1", true, Some("schedule-1"))
            .await
            .expect("scheduled snapshot");
        assert_eq!(
            runner.command_lines(),
            vec![format!(
                "{ZFS_BIN} snapshot -r -o user:naslos:schedule=schedule-1 tank/data@s1"
            )]
        );
    }

    #[tokio::test]
    async fn rollback_refuses_newer_snapshots_without_destroy_newer() {
        let runner = std::sync::Arc::new(ScriptedRunner::new(vec![
            ("list", Ok(snapshot_rows())),
            ("holds", Ok(String::new())),
        ]));
        let zfs = client(runner.clone());
        let err = zfs
            .rollback("tank/data", "s1", false)
            .await
            .expect_err("newer snapshots must be refused");
        assert!(err.to_string().contains("newer snapshot"), "{err}");
        assert!(!runner
            .command_lines()
            .iter()
            .any(|line| line.contains("rollback")));
    }

    #[tokio::test]
    async fn rollback_refuses_schedule_owned_held_or_cloned_newer_snapshots() {
        let rows = snapshot_listing(&[
            "tank/data@s1\t100\t1\t1K\t512\t-\t-\t0",
            "tank/data@s2\t200\t2\t2K\t1K\t-\tschedule-1\t0",
        ]);
        let runner = std::sync::Arc::new(ScriptedRunner::new(vec![
            ("list", Ok(rows)),
            ("holds", Ok(String::new())),
        ]));
        let zfs = client(runner.clone());
        let err = zfs
            .rollback("tank/data", "s1", true)
            .await
            .expect_err("schedule-owned newer snapshot must be protected");
        assert!(err.to_string().contains("schedule-owned"), "{err}");
        assert!(err.to_string().contains("tank/data@s2"), "{err}");

        let rows = snapshot_listing(&[
            "tank/data@s1\t100\t1\t1K\t512\t-\t-\t0",
            "tank/data@s2\t200\t2\t2K\t1K\t-\t-\t1",
        ]);
        let holds = "tank/data@s2\trelease-hold\tSun Dec 13 21:57 2026\n";
        let runner = std::sync::Arc::new(ScriptedRunner::new(vec![
            ("list", Ok(rows)),
            ("holds", Ok(holds.to_string())),
        ]));
        let zfs = client(runner.clone());
        let err = zfs
            .rollback("tank/data", "s1", true)
            .await
            .expect_err("held newer snapshot must be protected");
        assert!(err.to_string().contains("held"), "{err}");
        assert!(err.to_string().contains("tank/data@s2"), "{err}");
        assert!(!runner
            .command_lines()
            .iter()
            .any(|line| line.contains("rollback")));

        let rows = snapshot_listing(&[
            "tank/data@s1\t100\t1\t1K\t512\t-\t-\t0",
            "tank/data@s2\t200\t2\t2K\t1K\ttank/data-clone\t-\t0",
        ]);
        let runner = std::sync::Arc::new(ScriptedRunner::new(vec![
            ("list", Ok(rows)),
            ("holds", Ok(String::new())),
        ]));
        let zfs = client(runner.clone());
        let err = zfs
            .rollback("tank/data", "s1", true)
            .await
            .expect_err("cloned newer snapshot must be protected");
        assert!(err.to_string().contains("cloned"), "{err}");
        assert!(err.to_string().contains("tank/data@s2"), "{err}");
        assert!(!runner
            .command_lines()
            .iter()
            .any(|line| line.contains("rollback")));
    }

    #[tokio::test]
    async fn rollback_with_destroy_newer_runs_dash_r() {
        let runner = std::sync::Arc::new(ScriptedRunner::new(vec![
            ("list", Ok(snapshot_rows())),
            ("holds", Ok(String::new())),
            ("rollback", Ok(String::new())),
        ]));
        let zfs = client(runner.clone());
        zfs.rollback("tank/data", "s1", true)
            .await
            .expect("rollback");
        assert_eq!(
            runner.command_lines().last().unwrap(),
            &format!("{ZFS_BIN} rollback -r tank/data@s1")
        );
    }

    #[tokio::test]
    async fn destroy_snapshot_refuses_holds_and_clones() {
        let runner = std::sync::Arc::new(ScriptedRunner::new(vec![(
            "holds",
            Ok("tank/data@s1\tkeep\tSun Dec 13 21:57 2026\n".to_string()),
        )]));
        let zfs = client(runner.clone());
        let err = zfs
            .destroy_snapshot("tank/data", "s1")
            .await
            .expect_err("a held snapshot must be refused");
        assert!(err.to_string().contains("held"), "{err}");
        assert!(!runner
            .command_lines()
            .iter()
            .any(|line| line.contains("destroy")));
        let holds_call = runner
            .calls()
            .into_iter()
            .find(|(_, args)| args.first().map(String::as_str) == Some("holds"))
            .expect("the destroy preflight queries holds");
        assert_eq!(
            holds_call.1,
            strings(&["holds", "-H", "tank/data@s1"]),
            "zfs holds must get -H and a snapshot operand"
        );
        assert!(holds_call.1[2].contains('@'), "{:?}", holds_call.1);

        let runner = std::sync::Arc::new(ScriptedRunner::new(vec![
            ("holds", Ok(String::new())),
            ("get", Ok("tank/data-clone\n".to_string())),
        ]));
        let zfs = client(runner.clone());
        let err = zfs
            .destroy_snapshot("tank/data", "s1")
            .await
            .expect_err("a cloned snapshot must be refused");
        assert!(err.to_string().contains("clone"), "{err}");
        assert!(!runner
            .command_lines()
            .iter()
            .any(|line| line.contains("destroy")));
    }

    #[tokio::test]
    async fn hold_and_release_build_argv() {
        let runner = std::sync::Arc::new(ScriptedRunner::default());
        let zfs = client(runner.clone());
        zfs.hold_snapshot("tank/data", "s1", "keep")
            .await
            .expect("hold");
        zfs.release_snapshot("tank/data", "s1", "keep")
            .await
            .expect("release");
        assert_eq!(
            runner.command_lines(),
            vec![
                format!("{ZFS_BIN} hold keep tank/data@s1"),
                format!("{ZFS_BIN} release keep tank/data@s1"),
            ]
        );
        assert!(zfs.hold_snapshot("tank/data", "s1", "-bad").await.is_err());
        assert!(zfs
            .hold_snapshot("tank/data", "s1", "has space")
            .await
            .is_err());
    }

    #[tokio::test]
    async fn clone_and_promote_validate_and_build_argv() {
        let runner = std::sync::Arc::new(ScriptedRunner::new(vec![(
            "list",
            Ok("tank/data@s1\t-\n".to_string()),
        )]));
        let zfs = client(runner.clone());
        zfs.clone_snapshot("tank/data", "s1", "tank/data-clone")
            .await
            .expect("clone");
        zfs.promote_dataset("tank/data-clone")
            .await
            .expect("promote");
        assert_eq!(
            runner.command_lines(),
            vec![
                format!("{ZFS_BIN} clone tank/data@s1 tank/data-clone"),
                format!("{ZFS_BIN} list -H -o origin,encryption tank/data-clone"),
                format!("{ZFS_BIN} promote tank/data-clone"),
            ]
        );

        let before = runner.command_lines().len();
        assert!(zfs
            .clone_snapshot("tank/data", "s1", "other/data-clone")
            .await
            .is_err());
        assert_eq!(runner.command_lines().len(), before, "no cross-pool clone");
        assert!(zfs
            .clone_snapshot("tank/data", "s1", "/tank/escape")
            .await
            .is_err());
    }

    #[tokio::test]
    async fn promote_refuses_a_non_clone_and_an_encrypted_clone() {
        let runner = std::sync::Arc::new(ScriptedRunner::new(vec![(
            "list",
            Ok("-\t-\n".to_string()),
        )]));
        let zfs = client(runner.clone());
        let err = zfs
            .promote_dataset("tank/data")
            .await
            .expect_err("a non-clone must be refused");
        assert!(err.to_string().contains("not a clone"), "{err}");
        assert!(!runner
            .command_lines()
            .iter()
            .any(|line| line.contains("promote")));

        let runner = std::sync::Arc::new(ScriptedRunner::new(vec![(
            "list",
            Ok("tank/data@s1\taes-256-gcm\n".to_string()),
        )]));
        let zfs = client(runner.clone());
        let err = zfs
            .promote_dataset("tank/data")
            .await
            .expect_err("an encrypted clone must be refused");
        assert!(err.to_string().contains("encrypted"), "{err}");
        assert!(!runner
            .command_lines()
            .iter()
            .any(|line| line.contains("promote")));
    }

    #[tokio::test]
    async fn snapshot_order_uses_createtxg_when_creation_ties() {
        let rows = snapshot_listing(&[
            "tank/data@newer-name\t100\t20\t1K\t512\t-\t-\t0",
            "tank/data@older-name\t100\t10\t1K\t512\t-\t-\t0",
        ]);
        let runner = std::sync::Arc::new(ScriptedRunner::new(vec![
            ("list", Ok(rows)),
            ("holds", Ok(String::new())),
        ]));
        let zfs = client(runner);
        let details = zfs.snapshot_details("tank/data").await.expect("details");
        assert_eq!(details[0].name, "older-name");
        assert_eq!(details[1].name, "newer-name");
    }

    #[tokio::test]
    async fn hold_rows_keep_a_tag_with_spaces_and_a_real_tag_named_tag() {
        let rows = snapshot_listing(&["tank/data@s1\t100\t1\t1K\t512\t-\t-\t2"]);
        let holds = "tank/data@s1\tkeep me\tSun Dec 13 21:57 2026\ntank/data@s1\tTAG\tSun Dec 13 21:57 2026\n";
        let runner = std::sync::Arc::new(ScriptedRunner::new(vec![
            ("list", Ok(rows)),
            ("holds", Ok(holds.to_string())),
        ]));
        let zfs = client(runner);
        let details = zfs.snapshot_details("tank/data").await.expect("details");
        assert_eq!(
            details[0].holds,
            vec!["TAG".to_string(), "keep me".to_string()]
        );
    }

    #[tokio::test]
    async fn a_failed_holds_read_is_an_error_not_an_empty_list() {
        let rows = snapshot_listing(&["tank/data@s1\t100\t1\t1K\t512\t-\t-\t1"]);
        let runner = std::sync::Arc::new(ScriptedRunner::new(vec![
            ("list", Ok(rows)),
            (
                "holds",
                Err(RunError {
                    output: "permission denied".to_string(),
                    message: "holds failed".to_string(),
                }),
            ),
        ]));
        let zfs = client(runner);
        let err = zfs
            .snapshot_details("tank/data")
            .await
            .expect_err("a failed hold read must fail closed");
        assert!(err.to_string().contains("holds"), "{err}");
    }

    #[tokio::test]
    async fn unparseable_userrefs_still_queries_holds() {
        let rows = snapshot_listing(&["tank/data@s1\t100\t1\t1K\t512\t-\t-\t-"]);
        let holds = "tank/data@s1\tkeep\tSun Dec 13 21:57 2026\n";
        let runner = std::sync::Arc::new(ScriptedRunner::new(vec![
            ("list", Ok(rows)),
            ("holds", Ok(holds.to_string())),
        ]));
        let zfs = client(runner.clone());
        let details = zfs.snapshot_details("tank/data").await.expect("details");
        assert_eq!(details[0].holds, vec!["keep".to_string()]);
        assert!(runner
            .calls()
            .iter()
            .any(|(_, args)| args.first().map(String::as_str) == Some("holds")));
    }

    #[test]
    fn hold_parser_reads_tab_fields_and_keeps_a_tag_with_spaces() {
        assert_eq!(
            parse_hold_line("tank/data@s1\tmy tag\tSun Dec 13 21:57 2026"),
            Some(("tank/data@s1".to_string(), "my tag".to_string()))
        );
        assert_eq!(
            parse_hold_line("tank/data@s1\tkeep\tSun Dec 13 21:57 2026\r"),
            Some(("tank/data@s1".to_string(), "keep".to_string()))
        );
        assert_eq!(parse_hold_line(""), None);
        assert_eq!(
            parse_hold_line("tank/data@s1\t\tSun Dec 13 21:57 2026"),
            None
        );
    }

    #[tokio::test]
    async fn holds_argv_uses_only_snapshot_paths_and_skips_unheld_snapshots() {
        let rows = snapshot_listing(&[
            "tank/data@s1\t100\t1\t1K\t512\t-\t-\t1",
            "tank/data@s2\t200\t2\t2K\t1K\t-\t-\t2",
        ]);
        let holds = "tank/data@s1\tkeep\tSun Dec 13 21:57 2026\ntank/data@s2\tmy tag\tSun Dec 13 21:57 2026\n";
        let runner = std::sync::Arc::new(ScriptedRunner::new(vec![
            ("list", Ok(rows)),
            ("holds", Ok(holds.to_string())),
        ]));
        let zfs = client(runner.clone());
        let details = zfs.snapshot_details("tank/data").await.expect("details");
        assert_eq!(details[1].holds, vec!["my tag".to_string()]);
        let holds_call = runner
            .calls()
            .into_iter()
            .find(|(_, args)| args.first().map(String::as_str) == Some("holds"))
            .expect("one holds call");
        assert_eq!(
            holds_call.1,
            strings(&["holds", "-H", "tank/data@s1", "tank/data@s2"])
        );
        assert!(
            holds_call.1.iter().skip(2).all(|arg| arg.contains('@')),
            "zfs holds only accepts snapshots, not a filesystem: {:?}",
            holds_call.1
        );

        let runner = std::sync::Arc::new(ScriptedRunner::new(vec![(
            "list",
            Ok(snapshot_listing(&[
                "tank/data@s1\t100\t1\t1K\t512\t-\t-\t0",
            ])),
        )]));
        let zfs = client(runner.clone());
        zfs.snapshot_details("tank/data").await.expect("details");
        assert!(
            !runner
                .calls()
                .iter()
                .any(|(_, args)| args.first().map(String::as_str) == Some("holds")),
            "no holds call when userrefs is zero"
        );
    }

    #[tokio::test]
    async fn snapshot_details_read_sizes_holds_schedule_and_clones() {
        let rows = snapshot_listing(&[
            "tank/data@s1\t100\t1\t1024\t512\t-\t-\t0",
            "tank/data@s2\t200\t2\t2048\t1024\ttank/data-clone\tschedule-1\t1",
        ]);
        let holds = "tank/data@s2\tauto\tSun Dec 13 21:57 2026\n";
        let runner = std::sync::Arc::new(ScriptedRunner::new(vec![
            ("list", Ok(rows)),
            ("holds", Ok(holds.to_string())),
        ]));
        let zfs = client(runner);
        let details = zfs.snapshot_details("tank/data").await.expect("details");
        assert_eq!(details.len(), 2);
        assert_eq!(details[0].name, "s1");
        assert_eq!(details[0].creation, 100);
        assert_eq!(details[0].used_bytes, 1024);
        assert_eq!(details[0].referenced_bytes, 512);
        assert!(details[0].holds.is_empty());
        assert!(!details[0].schedule_owned);
        assert_eq!(details[1].name, "s2");
        assert_eq!(details[1].holds, vec!["auto".to_string()]);
        assert_eq!(details[1].schedule, "schedule-1");
        assert!(details[1].schedule_owned);
        assert_eq!(details[1].clones, vec!["tank/data-clone".to_string()]);
    }
}
