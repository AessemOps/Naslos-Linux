//! ZFS pool/dataset handlers (port of `api/internal/server/zfs.go`).
//!
//! Pool operations are executed by the privileged naslos-agent DaemonSet; this
//! layer validates first (fail fast with 400) and maps agent errors to the right
//! status (`writeAgentError`).

use crate::agent::{AgentError, CreatePoolRequest};
use crate::dataset_encryption::{self, KeyFormat, RawKey};
use crate::json;
use crate::logsafe;
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

// ---- Dataset mutation serialization --------------------------------------

/// One async mutex per dataset path. The agent serializes too, but the API's
/// check-then-act sequence (ownership checks, GUID capture, key deletion) must
/// also see one mutation at a time for a name.
static DATASET_LOCKS: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    OnceLock::new();

/// Serialize create/destroy/zvol-create/zvol-delete/receive for one name.
pub(crate) async fn lock_dataset(name: &str) -> tokio::sync::OwnedMutexGuard<()> {
    let lock = {
        let locks = DATASET_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
        let mut locks = locks.lock().unwrap();
        locks
            .entry(name.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    };
    lock.lock_owned().await
}

/// Component-boundary overlap: equal, or one path is inside the other. A
/// prefix check alone (`starts_with("/var/mnt/tank")`) would call
/// `/var/mnt/tank2` a child of `/var/mnt/tank`.
pub(crate) fn paths_overlap(a: &str, b: &str) -> bool {
    let a = a.trim_end_matches('/');
    let b = b.trim_end_matches('/');
    if a.is_empty() || b.is_empty() {
        return false;
    }
    a == b || a.starts_with(&format!("{b}/")) || b.starts_with(&format!("{a}/"))
}

/// Mountpoints of a dataset and every descendant, plus the server-chosen
/// mountpoint for the target itself (covers `canmount=off`/`none` subtrees).
fn subtree_mountpoints(datasets: &[crate::agent::Dataset], name: &str) -> Vec<String> {
    let prefix = format!("{name}/");
    let mut points: Vec<String> = datasets
        .iter()
        .filter(|d| d.name == name || d.name.starts_with(&prefix))
        .filter(|d| !d.mountpoint.is_empty() && d.mountpoint != "none")
        .map(|d| d.mountpoint.trim_end_matches('/').to_string())
        .collect();
    let expected = format!("/var/mnt/{name}");
    if !points.contains(&expected) {
        points.push(expected);
    }
    points
}

/// The VM that owns a dataset path, if any. `<pool>/vms` is reserved for VM
/// storage; `<pool>/vms/<name>` is one VM's disk dataset.
fn vm_dataset_owner(state: &AppState, name: &str) -> Option<String> {
    let (pool, rest) = name.split_once('/')?;
    if rest == "vms" {
        return Some("the VM dataset tree (<pool>/vms)".to_string());
    }
    let vm_part = rest.strip_prefix("vms/")?;
    let vm_name = vm_part.split('/').next().unwrap_or(vm_part);
    if vm_name == "isos" {
        return Some("the VM image library (<pool>/vms/isos)".to_string());
    }
    if let Some(vm) = state.vms.get(vm_name) {
        if vm.pool == pool {
            return Some(format!("VM {vm_name:?}"));
        }
    }
    if vm_part.is_empty() {
        Some("the VM dataset tree (<pool>/vms)".to_string())
    } else {
        Some(format!("the VM dataset tree (<pool>/vms/{vm_name})"))
    }
}

// ---- Validation (ported from zfs.go) -------------------------------------

/// ZFS-safe pool charset: must start alphanumerically.
pub fn is_valid_pool_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
}

/// Dataset component charset: `^[A-Za-z0-9][A-Za-z0-9._-]*$`.
pub fn is_valid_dataset_component(part: &str) -> bool {
    let mut chars = part.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn valid_topologies() -> [&'static str; 7] {
    [
        "", "single", "mirror", "raidz", "raidz1", "raidz2", "raidz3",
    ]
}

/// ZFS's minimum disk count per topology (mirrors the agent).
pub fn vdev_minimum_disks(topology: &str) -> Option<usize> {
    match topology {
        "" | "single" | "stripe" => Some(1),
        "mirror" | "raidz" | "raidz1" => Some(2),
        "raidz2" => Some(3),
        "raidz3" => Some(4),
        _ => None,
    }
}

fn matches_size(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    if b.is_empty() || !b[0].is_ascii_digit() {
        return false;
    }
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    if i < b.len() && b[i] == b'.' {
        i += 1;
        if i >= b.len() || !b[i].is_ascii_digit() {
            return false;
        }
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
    }
    if i < b.len() {
        if !matches!(b[i], b'K' | b'M' | b'G' | b'T' | b'P' | b'E') {
            return false;
        }
        i += 1;
    }
    i == b.len()
}

fn valid_compression(v: &str) -> bool {
    matches!(
        v,
        "on" | "off" | "lz4" | "zstd" | "zstd-fast" | "gzip" | "gzip-1" | "gzip-9" | "lzjb" | "zle"
    )
}

/// Parse a validated ZFS size (`10G`, `1.5T`, `4096`) into bytes.
fn parse_size_bytes(raw: &str) -> Option<u64> {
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
    if bytes >= u64::MAX as f64 {
        return None;
    }
    // Do not round: `0.1` is not a byte and `1023.5` is not a power of two.
    // Fractional byte counts are refused rather than silently rounded.
    if bytes < 1.0 || bytes.fract() != 0.0 {
        return None;
    }
    Some(bytes as u64)
}

/// Validate a zvol size (creation and resize).
pub fn validate_zvol_size(raw: &str) -> Result<u64, String> {
    let value = raw.trim();
    if value.is_empty() {
        return Err("zvol size is required (for example 10G)".into());
    }
    parse_size_bytes(value)
        .ok_or_else(|| format!("invalid zvol size {value:?}: use a size such as 10G"))
}

/// Validate `volblocksize`: a power of two from 512 bytes to 16 MiB.
pub fn validate_volblocksize(raw: &str) -> Result<(), String> {
    let value = raw.trim();
    let bytes = parse_size_bytes(value).ok_or_else(|| {
        format!("invalid volblocksize {value:?}: use a power of two from 512 to 16M")
    })?;
    if !(512..=16 * 1024 * 1024).contains(&bytes) || !bytes.is_power_of_two() {
        return Err(format!(
            "invalid volblocksize {value:?}: use a power of two from 512 to 16M"
        ));
    }
    Ok(())
}

/// Validate the properties a zvol is created with.
pub fn validate_zvol_options(options: &HashMap<String, String>) -> Result<(), String> {
    for (key, raw) in options {
        let value = raw.trim();
        match key.as_str() {
            "volblocksize" => validate_volblocksize(value)?,
            "compression" => {
                if !valid_compression(value) {
                    return Err(format!("unsupported compression {value:?}"));
                }
            }
            "volsize" => {
                return Err("set the size with the size field, not a volsize option".into())
            }
            "quota" | "recordsize" | "atime" | "copies" | "readonly" => {
                return Err(format!(
                    "{key} is a dataset option; it cannot be set on a zvol"
                ))
            }
            _ => return Err(format!("unsupported zvol option {key:?}")),
        }
    }
    Ok(())
}

/// Validate a dataset name relative to its pool.
pub fn validate_dataset_name(name: &str) -> Result<(), String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("dataset name is required".into());
    }
    if trimmed != name {
        return Err("dataset name must not start or end with whitespace".into());
    }
    if trimmed.len() > 200 {
        return Err("dataset name must be 200 characters or fewer".into());
    }
    if trimmed.starts_with('/') {
        return Err("dataset name must be relative to its pool, not a path".into());
    }
    if trimmed.contains('@') {
        return Err("dataset name must not contain '@' (that is a snapshot)".into());
    }
    for part in trimmed.split('/') {
        if !is_valid_dataset_component(part) {
            return Err(format!(
                "invalid dataset name {trimmed:?}: each part must start with a letter or digit and contain only letters, digits, '.', '_' or '-'"
            ));
        }
    }
    Ok(())
}

/// Validate a full dataset path (`pool/name[/…]`).
///
/// This is deliberately more permissive than [`validate_dataset_name`]: it is
/// used for datasets that already exist and must support names ZFS allows but
/// the UI no longer creates, notably TrueNAS's `.system` tree. It still rejects
/// absolute paths, snapshots, and empty/`.`/`..` components.
pub fn validate_dataset_path(name: &str) -> Result<(), String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("dataset name is required".into());
    }
    if trimmed != name {
        return Err("dataset name must not start or end with whitespace".into());
    }
    if trimmed.starts_with('/') {
        return Err("dataset name must be relative to its pool, not an absolute path".into());
    }
    if trimmed.contains('@') {
        return Err("dataset name must not contain '@' (that is a snapshot)".into());
    }
    let parts: Vec<&str> = trimmed.split('/').collect();
    if parts.len() < 2 {
        return Err(format!("dataset {trimmed:?} must be <pool>/<name>"));
    }
    if !is_valid_pool_name(parts[0]) {
        return Err(format!("invalid pool name {:?}", parts[0]));
    }
    for part in &parts[1..] {
        if part.is_empty() || *part == "." || *part == ".." {
            return Err(format!("invalid dataset path {trimmed:?}"));
        }
        if part.chars().any(char::is_control) {
            return Err(format!("invalid dataset path {trimmed:?}"));
        }
    }
    Ok(())
}

/// Validate a snapshot name (the part after `@`). Mirrors the agent's
/// validator so a bad name is refused before it reaches a command line.
pub fn validate_snapshot_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("snapshot name is required".into());
    }
    if name != name.trim() {
        return Err("snapshot name must not start or end with whitespace".into());
    }
    if name.starts_with('-') {
        return Err(format!("snapshot name {name:?} must not start with '-'"));
    }
    if name.contains('@') || name.contains(' ') || name.contains('/') || name.contains('\\') {
        return Err(format!(
            "snapshot name {name:?} must not contain '@', '/', '\\' or spaces"
        ));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '+' | '-'))
    {
        return Err(format!(
            "snapshot name {name:?} must be letters, digits, '.', '_', ':', '+' or '-'"
        ));
    }
    Ok(())
}

/// Validate a dataset create request's options.
pub fn validate_dataset_create_options(options: &HashMap<String, String>) -> Result<(), String> {
    // Encryption shape is checked first: a malformed request gets a precise
    // error, and a well-formed one is refused until key custody, unlock/lock
    // and encrypted send ship (FR-ENC; docs/dataset-encryption.md).
    crate::dataset_encryption::validate_create_options(options)?;
    for (key, raw) in options {
        let value = raw.trim();
        match key.as_str() {
            "volblocksize" | "volsize" | "volmode" => {
                return Err(format!("{key} is a zvol property; create a zvol instead"))
            }
            "compression" => {
                if !valid_compression(value) {
                    return Err(format!("unsupported compression {value:?}"));
                }
            }
            "quota" => {
                if !value.is_empty() && value != "none" && !matches_size(value) {
                    return Err(format!(
                        "invalid quota {value:?}: use a size such as 500G, or none"
                    ));
                }
            }
            "recordsize" => {
                if !matches_size(value) {
                    return Err(format!("invalid recordsize {value:?}"));
                }
            }
            "atime" | "readonly" => {
                if value != "on" && value != "off" {
                    return Err(format!("{key} must be on or off"));
                }
            }
            "copies" => {
                if value != "1" && value != "2" && value != "3" {
                    return Err("copies must be 1, 2 or 3".into());
                }
            }
            "special_small_blocks" => validate_special_small_blocks(value)?,
            // Shape validated by `dataset_encryption::validate_create_options`
            // above; the agent owns `keylocation` and the key itself.
            "encryption" | "keyformat" => {}
            _ => return Err(format!("unsupported dataset option {key:?}")),
        }
    }
    Ok(())
}

/// The properties a dataset edit may change (FR-STO-17). They sit beside the
/// create allow-list above and deliberately exclude create-only properties
/// (encryption, key material, mountpoint, canmount, …).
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

/// Validate a dataset property edit against the same rules the create path
/// uses, plus `refquota`, `reservation` and `snapdir`. Unknown keys are
/// refused, never passed to `zfs set`.
pub fn validate_dataset_update_options(options: &HashMap<String, String>) -> Result<(), String> {
    if options.is_empty() {
        return Err("no dataset properties to set".into());
    }
    for (key, raw) in options {
        if !DATASET_UPDATE_PROPERTIES.contains(&key.as_str()) {
            return Err(format!(
                "unsupported dataset property {key:?}: allowed properties are {}",
                DATASET_UPDATE_PROPERTIES.join(", ")
            ));
        }
        let value = raw.trim();
        match key.as_str() {
            "compression" => {
                if !valid_compression(value) {
                    return Err(format!("unsupported compression {value:?}"));
                }
            }
            "recordsize" => {
                if !matches_size(value) {
                    return Err(format!("invalid recordsize {value:?}"));
                }
            }
            "atime" => {
                if value != "on" && value != "off" {
                    return Err("atime must be on or off".into());
                }
            }
            "quota" | "refquota" | "reservation" => {
                if !value.is_empty() && value != "none" && !matches_size(value) {
                    return Err(format!(
                        "invalid {key} {value:?}: use a size such as 500G, or none"
                    ));
                }
            }
            "special_small_blocks" => validate_special_small_blocks(value)?,
            "snapdir" => {
                if value != "hidden" && value != "visible" {
                    return Err("snapdir must be hidden or visible".into());
                }
            }
            _ => unreachable!("the allow-list was checked above"),
        }
    }
    Ok(())
}

/// Validate a snapshot hold tag before it becomes an argv element.
pub fn validate_hold_tag(tag: &str) -> Result<(), String> {
    if tag.is_empty() {
        return Err("hold tag is required".into());
    }
    if tag.len() > 128 {
        return Err("hold tag must be 128 characters or fewer".into());
    }
    if tag.starts_with('-') {
        return Err(format!("hold tag {tag:?} must not start with '-'"));
    }
    if tag.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!(
            "hold tag {tag:?} must not contain whitespace or control characters"
        ));
    }
    Ok(())
}

/// Validate a clone target: a new dataset in the same pool, strict component
/// charset (never a path that lets ZFS place it elsewhere).
pub fn validate_clone_target(source: &str, target: &str) -> Result<(), String> {
    validate_dataset_path(source)?;
    validate_dataset_path(target)?;
    if source == target {
        return Err(format!(
            "clone target {target:?} must be a new dataset, not the source itself"
        ));
    }
    let source_pool = source.split('/').next().unwrap_or_default();
    let target_pool = target.split('/').next().unwrap_or_default();
    if source_pool.is_empty() || source_pool != target_pool {
        return Err(format!(
            "clone target {target:?} must be in the same pool as {source:?}"
        ));
    }
    let rest = target
        .strip_prefix(&format!("{source_pool}/"))
        .unwrap_or_default();
    validate_dataset_name(rest)?;
    Ok(())
}

/// `special_small_blocks` (FR-STO-14): `0`/`none` or a power of two from 512
/// bytes to 1 MiB. Mirrors the agent so a bad value is refused with a 400
/// before the agent is called.
pub fn validate_special_small_blocks(raw: &str) -> Result<(), String> {
    let value = raw.trim();
    if value.is_empty() || value == "0" || value == "none" {
        return Ok(());
    }
    let bytes = parse_size_bytes(value).ok_or_else(|| {
        format!("invalid special_small_blocks {value:?}: use 0/none or a size such as 32K")
    })?;
    if !(512..=1024 * 1024).contains(&bytes) || !bytes.is_power_of_two() {
        return Err(format!(
            "special_small_blocks {value:?} must be a power of two from 512 bytes to 1M"
        ));
    }
    Ok(())
}

/// Pool-create options. Encryption is create-only in ZFS: `zpool create`
/// cannot apply it and a follow-up `zfs set encryption=…` always fails, so the
/// request is refused before any disk is wiped (R-043).
pub fn validate_pool_create_options(options: &HashMap<String, String>) -> Result<(), String> {
    for key in options.keys() {
        if matches!(
            key.as_str(),
            "encryption" | "keyformat" | "keylocation" | "encryptionroot"
        ) {
            return Err(format!(
                "{key} is a create-only encryption property; a pool cannot be created with it (create the pool, then create encrypted child datasets)"
            ));
        }
        if matches!(key.as_str(), "volsize" | "volblocksize" | "volmode") {
            return Err(format!(
                "{key} is a zvol property and cannot be set on a pool"
            ));
        }
    }
    validate_dataset_create_options(options)
}

fn nonempty_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// `sd[a-z]+[0-9]*`, `vd...`, `hd...`, `xvd...`; returns (prefix, letters, digits).
fn parse_sd_family(name: &str) -> Option<(&'static str, &str, &str)> {
    for prefix in ["sd", "vd", "hd", "xvd"] {
        let Some(rest) = name.strip_prefix(prefix) else {
            continue;
        };
        let split = rest
            .find(|c: char| !c.is_ascii_lowercase())
            .unwrap_or(rest.len());
        if split == 0 {
            return None;
        }
        let letters = &rest[..split];
        let digits = &rest[split..];
        if digits.bytes().all(|b| b.is_ascii_digit()) {
            return Some((prefix, letters, digits));
        }
        return None;
    }
    None
}

/// `nvme[0-9]+n[0-9]+(p[0-9]+)?`; returns (whole-disk name, partition part).
fn parse_nvme_name(name: &str) -> Option<(&str, Option<&str>)> {
    let rest = name.strip_prefix("nvme")?;
    let n_pos = rest.find('n')?;
    let controller = &rest[..n_pos];
    let after = &rest[n_pos + 1..];
    if !nonempty_digits(controller) {
        return None;
    }
    let (namespace, partition) = match after.split_once('p') {
        Some((ns, part)) => {
            if !nonempty_digits(part) {
                return None;
            }
            (ns, Some(part))
        }
        None => (after, None),
    };
    if !nonempty_digits(namespace) {
        return None;
    }
    let base_end = "nvme".len() + controller.len() + 1 + namespace.len();
    Some((&name[..base_end], partition))
}

/// `mmcblk[0-9]+(p[0-9]+)?`; returns (whole-disk name, partition part).
fn parse_mmcblk_name(name: &str) -> Option<(&str, Option<&str>)> {
    let rest = name.strip_prefix("mmcblk")?;
    let (device, partition) = match rest.split_once('p') {
        Some((device, part)) => {
            if !nonempty_digits(part) {
                return None;
            }
            (device, Some(part))
        }
        None => (rest, None),
    };
    if !nonempty_digits(device) {
        return None;
    }
    let base_end = "mmcblk".len() + device.len();
    Some((&name[..base_end], partition))
}

/// Map a partition device (`/dev/sdc2`, `/dev/nvme0n1p1`) to its whole disk.
/// Returns `None` for a whole disk or a non-partition device.
///
/// Mirrors the agent's exact kernel grammar (`rust/agent/src/zfs/devices.rs`);
/// both copies are checked by `testdata/zfs_device_paths.txt`.
pub(crate) fn whole_disk_path(dev: &str) -> Option<String> {
    let name = dev.strip_prefix("/dev/")?;
    if let Some((prefix, letters, digits)) = parse_sd_family(name) {
        return (!digits.is_empty()).then(|| format!("/dev/{prefix}{letters}"));
    }
    if let Some((base, partition)) = parse_nvme_name(name) {
        return partition.map(|_| format!("/dev/{base}"));
    }
    if let Some((base, partition)) = parse_mmcblk_name(name) {
        return partition.map(|_| format!("/dev/{base}"));
    }
    None
}

/// The pure part of the disk check.
///
/// `signatures` maps a whole disk to the filesystem types found on it;
/// `wipe_confirmed` lists the disks the operator explicitly accepted erasing.
/// A ZFS signature (`zfs` in Talos's discovered volume names, `zfs_member` on
/// other tools) is never overridable: `wipefs --all` would destroy the label of
/// a pool that `zpool import` could still recover.
pub fn validate_disk_selection(
    disks: &[String],
    usable: &std::collections::HashSet<String>,
    in_pool: &HashMap<String, String>,
    signatures: &HashMap<String, Vec<String>>,
    wipe_confirmed: &[String],
) -> Result<(), String> {
    validate_disk_selection_with(disks, usable, in_pool, signatures, wipe_confirmed, &[])
}

/// Internal variant for the guided setup start-fresh create: after the job
/// has destroyed the existing pools with the operator's typed confirmation,
/// those pools' disks may still expose a ZFS signature until `wipefs`. Only
/// the consented devices of the just-destroyed pools are listed in
/// `allow_zfs_labels`; every other disk keeps the strict FR-STO-08 refusal.
fn validate_disk_selection_with(
    disks: &[String],
    usable: &std::collections::HashSet<String>,
    in_pool: &HashMap<String, String>,
    signatures: &HashMap<String, Vec<String>>,
    wipe_confirmed: &[String],
    allow_zfs_labels: &[String],
) -> Result<(), String> {
    let confirmed: std::collections::HashSet<&str> =
        wipe_confirmed.iter().map(|d| d.trim()).collect();
    let allowed_labels: std::collections::HashSet<&str> =
        allow_zfs_labels.iter().map(|d| d.trim()).collect();
    let mut seen = std::collections::HashSet::new();
    for disk in disks {
        let dev = disk.trim();
        if !dev.starts_with("/dev/") {
            return Err(format!("disk {disk:?} must be an absolute path under /dev"));
        }
        if !seen.insert(dev.to_string()) {
            return Err(format!("disk {dev} was selected twice"));
        }
        if let Some(owner) = in_pool.get(dev) {
            return Err(format!("disk {dev} already belongs to pool {owner:?}"));
        }
        if !usable.contains(dev) {
            return Err(format!(
                "disk {dev} is not a disk this node can use (unknown, or the system disk)"
            ));
        }
        if let Some(sigs) = signatures.get(dev) {
            if sigs.iter().any(|s| s == "zfs" || s == "zfs_member") && !allowed_labels.contains(dev)
            {
                return Err(format!(
                    "disk {dev} holds a ZFS pool label; import or destroy that pool first"
                ));
            }
            if !sigs.is_empty() && !confirmed.contains(dev) {
                return Err(format!(
                    "disk {dev} already contains data ({}) and will be erased; confirm the wipe for this disk",
                    sigs.join(", ")
                ));
            }
        }
    }
    Ok(())
}

// ---- Handlers ------------------------------------------------------------

#[allow(clippy::result_large_err)]
fn agent(state: &AppState) -> Result<Arc<crate::agent::Client>, Response> {
    state.agent.clone().ok_or_else(|| {
        json(
            StatusCode::BAD_GATEWAY,
            serde_json::json!({ "error": "agent client not configured" }),
        )
    })
}

/// How long the lock/unlock handlers wait for the consumer reconcile before
/// handing the rest to a background retry. The key change has already
/// succeeded; a slow reconcile must not hold the response (or the dataset
/// guard) open.
const INLINE_RECONCILE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The result of the bounded inline reconcile attempt.
#[derive(Debug)]
enum InlineReconcile {
    Applied,
    /// The attempt failed or exceeded its timeout; the payload is the reason.
    NeedsRetry(String),
}

/// Run one reconcile attempt, bounded by `timeout`.
async fn bounded_inline_attempt<F, Fut>(timeout: std::time::Duration, attempt: F) -> InlineReconcile
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    match tokio::time::timeout(timeout, attempt()).await {
        Ok(Ok(())) => InlineReconcile::Applied,
        Ok(Err(e)) => InlineReconcile::NeedsRetry(e),
        Err(_) => {
            InlineReconcile::NeedsRetry(format!("the reconcile did not finish within {timeout:?}"))
        }
    }
}

/// Re-evaluate locked-dataset consumers after a key-state change (FR-ENC-09).
///
/// A successful unlock must bring paused shares/apps back, and a lock must
/// withdraw them promptly, without waiting for the next restart or share edit.
/// One attempt runs inline under [`INLINE_RECONCILE_TIMEOUT`] so the handler
/// responds quickly and releases its dataset guard; if it fails or times out,
/// the remaining retries run in the background with backoff. The periodic
/// key-state reconcile in `main` is the final guarantee, so no path depends on
/// the handler waiting for a slow agent.
pub async fn reconcile_encrypted_consumers(state: Arc<AppState>) {
    match bounded_inline_attempt(INLINE_RECONCILE_TIMEOUT, || {
        apply_encrypted_consumers_once(&state)
    })
    .await
    {
        InlineReconcile::Applied => {}
        InlineReconcile::NeedsRetry(reason) => {
            tracing::warn!(
                "inline locked-dataset reconcile did not complete ({reason}); retrying in the background"
            );
            spawn_consumer_retry(state);
        }
    }
}

/// Retry the consumer reconcile in the background with backoff, so the handler
/// can return and release the dataset guard before any long work.
///
/// Single-flight (FR-ENC-09): at most one retry chain runs at a time. A trigger
/// that arrives while a chain is running only sets the dirty flag, so the
/// running chain repeats once more instead of spawning a second chain. This
/// stops a slow agent from multiplying the full reconcile once per tick.
static CONSUMER_RETRY_RUNNING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static CONSUMER_RETRY_DIRTY: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Claim the single-flight retry slot. Returns `true` when the caller owns the
/// slot and must spawn the coordinator; `false` when a coordinator already
/// runs (it has been marked dirty to run once more).
fn try_start_consumer_retry(
    running: &std::sync::atomic::AtomicBool,
    dirty: &std::sync::atomic::AtomicBool,
) -> bool {
    dirty.store(true, std::sync::atomic::Ordering::SeqCst);
    running
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        )
        .is_ok()
}

/// Releases the single-flight retry slot when the coordinator unwinds.
///
/// The coordinator normally clears `running` before it exits, but a panic or an
/// aborted task would otherwise leave the slot claimed forever, so later
/// triggers would silently no-op while the log still claims a retry is running.
/// The guard is disarmed whenever the slot is handed off or already released, so
/// it never clears a claim another coordinator owns.
struct ConsumerRetryGuard<'a> {
    running: &'a std::sync::atomic::AtomicBool,
    armed: bool,
}

impl<'a> ConsumerRetryGuard<'a> {
    fn new(running: &'a std::sync::atomic::AtomicBool) -> Self {
        Self {
            running,
            armed: true,
        }
    }

    /// Stop the guard from releasing the slot, because it has been handed off
    /// (a new coordinator owns it) or already released.
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ConsumerRetryGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.running
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

/// The single-flight coordinator: run `attempt` once, then exit, unless a
/// trigger set the dirty flag while it ran; in that case run once more. The
/// release/re-check after clearing `running` closes the race where a trigger
/// arrives exactly as the coordinator exits.
async fn run_consumer_retry_single_flight<F, Fut>(
    running: &std::sync::atomic::AtomicBool,
    dirty: &std::sync::atomic::AtomicBool,
    mut attempt: F,
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    use std::sync::atomic::Ordering;
    let mut guard = ConsumerRetryGuard::new(running);
    loop {
        dirty.store(false, Ordering::SeqCst);
        if let Err(e) = attempt().await {
            tracing::warn!(
                "could not re-apply locked-dataset consumers after an encryption state change; the periodic key-state reconcile will retry: {e}"
            );
        }
        // Release the slot, then re-check: a trigger that arrived after our
        // last store must be picked up by exactly one coordinator.
        running.store(false, Ordering::SeqCst);
        if !dirty.swap(false, Ordering::SeqCst) {
            guard.disarm();
            break;
        }
        if running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            // Another spawner owns the slot and will run the retry.
            guard.disarm();
            break;
        }
    }
}

fn spawn_consumer_retry(state: Arc<AppState>) {
    if !try_start_consumer_retry(&CONSUMER_RETRY_RUNNING, &CONSUMER_RETRY_DIRTY) {
        return;
    }
    tokio::spawn(async move {
        run_consumer_retry_single_flight(&CONSUMER_RETRY_RUNNING, &CONSUMER_RETRY_DIRTY, || {
            let state = state.clone();
            async move {
                retry_bounded(3, std::time::Duration::from_secs(2), || {
                    let state = state.clone();
                    async move { apply_encrypted_consumers_once(&state).await }
                })
                .await
            }
        })
        .await;
    });
}

/// Apply shares and app routes once, reporting every failure.
async fn apply_encrypted_consumers_once(state: &AppState) -> Result<(), String> {
    // Read the dataset state once and reuse it for both consumers, so a
    // lock/unlock does not hit the agent twice.
    let snapshot: Option<Vec<crate::agent::Dataset>> = match &state.agent {
        Some(agent) => match agent.list_datasets().await {
            Ok(datasets) => Some(datasets),
            Err(e) => {
                tracing::warn!("could not read datasets after an encryption state change: {e}");
                None
            }
        },
        None => None,
    };
    let mut errs = Vec::new();
    match crate::server::shares::apply_shares_config_with_snapshot(state, snapshot.as_deref()).await
    {
        Ok(_) => tracing::info!("re-applied shares after an encryption state change"),
        Err(e) => errs.push(format!("shares: {e}")),
    }
    if let Some(manager) = state.app_manager.clone() {
        // Only the lock-gated routes need to move here; the full startup
        // reconcile is not re-run from a lock/periodic event.
        if let Err(e) = manager.reconcile_key_state(snapshot.as_deref()).await {
            errs.push(format!("app routes: {e}"));
        }
    }
    if errs.is_empty() {
        Ok(())
    } else {
        Err(errs.join("; "))
    }
}

/// The periodic tick: a lightweight key-state reconcile (FR-ENC-09).
///
/// Reads the dataset lock state once, re-applies the shares config only when a
/// share's locked flag actually changed, and withdraws or restores only the app
/// routes whose withheld state changed. The full startup reconcile
/// (`reconcile_routes`) is never re-run from this tick.
async fn key_state_tick_once(state: &AppState) -> Result<(), String> {
    let snapshot: Option<Vec<crate::agent::Dataset>> = match &state.agent {
        Some(agent) => match agent.list_datasets().await {
            Ok(datasets) => Some(datasets),
            Err(e) => {
                tracing::warn!("key-state reconcile could not read datasets: {e}");
                None
            }
        },
        None => None,
    };

    let mut errs = Vec::new();
    match snapshot.as_deref() {
        Some(datasets) => {
            // Re-apply shares only if a share's locked flag moved or a previous
            // push failed (the dirty flag stays set until the node
            // acknowledges it, FR-ENC-09).
            let changed = state.shares.lock().unwrap().locked_state_differs(datasets);
            if changed {
                match crate::server::shares::apply_shares_config_with_snapshot(
                    state,
                    Some(datasets),
                )
                .await
                {
                    Ok(_) => tracing::info!("re-applied shares after a lock-state change"),
                    Err(e) => errs.push(format!("shares: {e}")),
                }
            }
        }
        None => {
            // The read failed: re-apply fail closed (withdraw shares under a
            // known-encrypted dataset, keep known-plain ones; cold start
            // withdraws everything). The apply re-reads the datasets itself, so
            // it either verifies the state or pushes the reduced config.
            if let Err(e) =
                crate::server::shares::apply_shares_config_with_snapshot(state, None).await
            {
                errs.push(format!("shares: {e}"));
            }
        }
    }
    if let Some(manager) = state.app_manager.clone() {
        if let Err(e) = manager.reconcile_key_state(snapshot.as_deref()).await {
            errs.push(format!("app routes: {e}"));
        }
    }
    if errs.is_empty() {
        Ok(())
    } else {
        Err(errs.join("; "))
    }
}

/// Run `attempt` up to `attempts` times, sleeping `base * attempt` between
/// failures. Returns the last error when every attempt fails.
async fn retry_bounded<F, Fut>(
    attempts: u32,
    base: std::time::Duration,
    mut attempt: F,
) -> Result<(), String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let mut last = String::new();
    for n in 1..=attempts {
        match attempt().await {
            Ok(()) => return Ok(()),
            Err(e) => {
                last = e;
                if n < attempts {
                    tracing::warn!("locked-dataset reconcile attempt {n}: {last}");
                    tokio::time::sleep(base * n).await;
                }
            }
        }
    }
    Err(last)
}

/// Periodically re-evaluate locked-dataset consumers (FR-ENC-09).
///
/// This is the retry guarantee behind [`reconcile_encrypted_consumers`]: even
/// if a lock/unlock's best-effort call fails (or the process was busy), shares
/// on a now-locked dataset and app routes on one are withdrawn within one
/// interval instead of waiting for a restart or an unrelated share edit. The
/// tick is lightweight (see [`key_state_tick_once`]); the full startup
/// reconcile is never re-run here. The interval defaults to 60 s and is
/// configurable with `ENCRYPTION_RECONCILE_SECONDS`.
pub async fn run_key_state_reconciler(state: Arc<AppState>) {
    let interval = std::env::var("ENCRYPTION_RECONCILE_SECONDS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|n| *n > 0)
        .map(std::time::Duration::from_secs)
        .unwrap_or(std::time::Duration::from_secs(60));
    let mut ticker = tokio::time::interval(interval);
    // A slow reconcile must not queue several runs back to back.
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticker.tick().await;
    tracing::info!("Key-state reconciler started (interval {interval:?})");
    loop {
        ticker.tick().await;
        if let Err(e) = key_state_tick_once(&state).await {
            tracing::warn!("key-state reconcile: {e}");
        }
    }
}

/// Map an agent client error to its HTTP status and message: agent-side
/// failures carry their upstream status (notably 503 degraded); transport
/// failures (status 0) become 502.
pub(crate) fn agent_failure(err: &AgentError) -> (StatusCode, String) {
    if err.status != 0 {
        (
            StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            err.message.clone(),
        )
    } else {
        (StatusCode::BAD_GATEWAY, err.to_string())
    }
}

/// Map an agent client error to HTTP.
pub fn write_agent_error(err: &AgentError) -> Response {
    let (status, message) = agent_failure(err);
    json(status, serde_json::json!({ "error": message }))
}

#[allow(clippy::result_large_err)]
pub async fn read_json<T: serde::de::DeserializeOwned>(body: Body) -> Result<T, Response> {
    let bytes = axum::body::to_bytes(body, 1 << 20).await.map_err(|e| {
        json(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": e.to_string() }),
        )
    })?;
    serde_json::from_slice(&bytes).map_err(|e| {
        json(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": e.to_string() }),
        )
    })
}

#[derive(Default, Deserialize)]
struct CreatePoolBody {
    #[serde(default)]
    name: String,
    #[serde(default)]
    topology: String,
    #[serde(default)]
    disks: Vec<String>,
    #[serde(default)]
    cache: String,
    #[serde(default)]
    options: HashMap<String, String>,
    /// Disks the operator explicitly accepted erasing (see
    /// `validate_disk_selection`).
    #[serde(default, rename = "wipeConfirmed")]
    wipe_confirmed: Vec<String>,
}

pub async fn pools_get(State(state): State<Arc<AppState>>) -> Response {
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client.list_pools().await {
        Ok(pools) => json(StatusCode::OK, serde_json::to_value(pools).unwrap()),
        Err(e) => write_agent_error(&e),
    }
}

/// A validated pool-create request, shared by `POST /api/volumes/zfs` and the
/// guided setup apply job so both run exactly the same guards.
pub(crate) struct PoolCreateArgs {
    pub name: String,
    pub topology: String,
    pub disks: Vec<String>,
    pub cache: String,
    pub options: HashMap<String, String>,
    pub wipe_confirmed: Vec<String>,
    /// Devices whose ZFS label belongs to an existing pool the start-fresh
    /// setup job just destroyed with typed confirmation. Empty everywhere else.
    pub allow_destroyed_zfs_labels: Vec<String>,
    /// The exact disks a guided-setup consent token binds. Rechecked against
    /// fresh discovery immediately before the agent create call; empty for the
    /// regular pool-create route.
    pub expected_disks: Vec<crate::setup::ConsentDisk>,
}

/// Validate and create a pool through the existing agent path. Every check
/// runs before the agent is called: ZFS-safe name, valid create options,
/// known topology, minimum disks, and the disk ownership/signature/wipe guard
/// (`validate_add_disks`).
pub(crate) async fn create_pool_with_guards(
    state: &AppState,
    req: &PoolCreateArgs,
) -> Result<crate::agent::CreatePoolResult, (StatusCode, String)> {
    let client = state.agent.clone().ok_or_else(|| {
        (
            StatusCode::BAD_GATEWAY,
            "agent client not configured".to_string(),
        )
    })?;
    if !is_valid_pool_name(&req.name) {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "invalid pool name {:?}: must start with a letter or digit and contain only letters, digits, '.', '_', ':' or '-'",
                req.name
            ),
        ));
    }
    if let Err(e) = validate_pool_create_options(&req.options) {
        return Err((StatusCode::BAD_REQUEST, e));
    }
    if req.disks.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "at least one disk is required".to_string(),
        ));
    }
    let topology = req.topology.trim().to_ascii_lowercase();
    if !valid_topologies().contains(&topology.as_str()) {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "unsupported topology {:?} (supported: single, mirror, raidz1, raidz2, raidz3)",
                req.topology
            ),
        ));
    }
    validate_add_disks_with_labels(
        state,
        &topology,
        &req.disks,
        &req.wipe_confirmed,
        &req.allow_destroyed_zfs_labels,
        &req.expected_disks,
    )
    .await?;
    if !req.cache.is_empty() {
        if let Err((status, message)) = validate_add_disks(
            state,
            "single",
            std::slice::from_ref(&req.cache),
            &req.wipe_confirmed,
        )
        .await
        {
            return Err((status, format!("cache device: {message}")));
        }
        if req.disks.iter().any(|d| d.trim() == req.cache.trim()) {
            return Err((
                StatusCode::BAD_REQUEST,
                "the cache device cannot also be a data disk".to_string(),
            ));
        }
    }
    let create = CreatePoolRequest {
        name: req.name.clone(),
        topology: req.topology.clone(),
        disks: req.disks.clone(),
        cache: req.cache.clone(),
        options: req.options.clone(),
    };
    client
        .create_pool(&create)
        .await
        .map_err(|e| agent_failure(&e))
}

pub async fn pools_post(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: CreatePoolBody = match read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let args = PoolCreateArgs {
        name: req.name.clone(),
        topology: req.topology.clone(),
        disks: req.disks.clone(),
        cache: req.cache.clone(),
        options: req.options.clone(),
        wipe_confirmed: req.wipe_confirmed.clone(),
        allow_destroyed_zfs_labels: Vec::new(),
        expected_disks: Vec::new(),
    };
    match create_pool_with_guards(&state, &args).await {
        Ok(report) => json(
            StatusCode::CREATED,
            serde_json::json!({
                "status": if report.partial { "pool created with warnings" } else { "pool created" },
                "pool": req.name,
                "topology": req.topology,
                "partial": report.partial,
                "warnings": report.warnings,
                "repair": report.repair,
            }),
        ),
        Err((status, message)) => json(status, serde_json::json!({ "error": message })),
    }
}

#[derive(Deserialize, Default)]
struct ImportBody {
    #[serde(default)]
    name: String,
    /// Explicit confirmation for `zpool import -f`.
    #[serde(default)]
    force: bool,
    /// Must repeat the pool name when `force` is set.
    #[serde(default)]
    confirm: String,
}

/// The pool name to import. An empty (or malformed) body is an error: the
/// agent refuses an empty name (import-all needs an explicit `all`), and the
/// API must never synthesize one by accident (AUD-2611-T4-1).
fn import_pool_name(req: ImportBody) -> Result<String, String> {
    if req.name.trim().is_empty() {
        return Err("name is required".to_string());
    }
    if !is_valid_pool_name(&req.name) {
        return Err(format!("invalid pool name {:?}", req.name));
    }
    Ok(req.name)
}

pub async fn import_get(State(state): State<Arc<AppState>>) -> Response {
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client.list_importable_pools().await {
        Ok(pools) => json(StatusCode::OK, serde_json::to_value(pools).unwrap()),
        Err(e) => write_agent_error(&e),
    }
}

/// Validate and import one pool through the existing agent path. Shared by
/// `POST /api/volumes/zfs/import` and the guided setup apply job; the forced
/// import confirmation rule is the same in both.
pub(crate) async fn import_pool_with_guards(
    state: &AppState,
    name: &str,
    force: bool,
    confirm: &str,
    expected: Option<&crate::setup::ConsentPool>,
) -> Result<(), (StatusCode, String)> {
    let client = state.agent.clone().ok_or_else(|| {
        (
            StatusCode::BAD_GATEWAY,
            "agent client not configured".to_string(),
        )
    })?;
    let confirm = confirm.trim().to_string();
    if force && confirm != name.trim() {
        return Err((
            StatusCode::BAD_REQUEST,
            "a forced import requires confirm=<pool name>; it can take over a pool another node still serves".to_string(),
        ));
    }
    let name = import_pool_name(ImportBody {
        name: name.to_string(),
        force,
        confirm: confirm.clone(),
    })
    .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    if let Some(expected) = expected {
        validate_import_consent_now(state, &client, &name, expected).await?;
    }
    client
        .import_pool(&name, force, &confirm)
        .await
        .map_err(|e| agent_failure(&e))
}

/// Revalidate an importable pool's bound topology and member disks right
/// before the agent imports it (FR-SETUP-04): the pool must still be
/// importable, the same device set must still belong to it, and each whole
/// disk's serial and size must match the consent payload.
async fn validate_import_consent_now(
    state: &AppState,
    client: &crate::agent::Client,
    name: &str,
    expected: &crate::setup::ConsentPool,
) -> Result<(), (StatusCode, String)> {
    let importable = client
        .list_importable_pools()
        .await
        .map_err(|e| agent_failure(&e))?;
    let Some(pool) = importable.iter().find(|pool| pool.name == name) else {
        return Err((
            StatusCode::CONFLICT,
            format!("pool {name:?} is no longer available for import; re-run POST /api/setup/plan"),
        ));
    };
    if pool.topology != expected.topology {
        return Err((
            StatusCode::CONFLICT,
            format!(
                "pool {name:?} topology changed since planning (planned {:?}, found {:?}); re-run POST /api/setup/plan",
                expected.topology, pool.topology
            ),
        ));
    }
    let mut live_keys: Vec<String> = pool
        .disks
        .iter()
        .map(|disk| super::setup::canonical_disk_key(disk))
        .collect();
    live_keys.sort();
    live_keys.dedup();
    let mut expected_keys: Vec<String> = expected
        .disks
        .iter()
        .map(|disk| super::setup::canonical_disk_key(&disk.device))
        .collect();
    expected_keys.sort();
    expected_keys.dedup();
    if live_keys != expected_keys {
        return Err((
            StatusCode::CONFLICT,
            format!(
                "the disks of importable pool {name:?} changed since planning; re-run POST /api/setup/plan"
            ),
        ));
    }
    let talos = state.talos.clone().ok_or_else(|| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Talos client not configured".to_string(),
        )
    })?;
    let discovered = talos
        .get_discovered_volumes()
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    for disk in &expected.disks {
        let key = super::setup::canonical_disk_key(&disk.device);
        let Some(found) = discovered
            .iter()
            .find(|d| super::setup::canonical_disk_key(&d.device_name) == key)
        else {
            // A file-backed or non-discovered pool member has no bound serial
            // or size at planning; its device membership was checked above.
            if disk.serial.is_empty() && disk.size == 0 {
                continue;
            }
            return Err((
                StatusCode::CONFLICT,
                format!(
                    "disk {} of pool {name:?} is no longer present; re-run POST /api/setup/plan",
                    disk.device
                ),
            ));
        };
        if found.serial != disk.serial {
            return Err((
                StatusCode::CONFLICT,
                format!(
                    "disk {} of pool {name:?} serial changed since planning (planned {:?}, found {:?}); re-run POST /api/setup/plan",
                    disk.device, disk.serial, found.serial
                ),
            ));
        }
        if found.size != disk.size {
            return Err((
                StatusCode::CONFLICT,
                format!(
                    "disk {} of pool {name:?} size changed since planning; re-run POST /api/setup/plan",
                    disk.device
                ),
            ));
        }
    }
    Ok(())
}

pub async fn import_post(State(state): State<Arc<AppState>>, body: Body) -> Response {
    // A malformed body must not degrade to an empty name: the agent refuses
    // that (it requires an explicit `all`), but the API should say so itself
    // instead of hiding the decode error (AUD-2611-T4-1).
    let req: ImportBody = match read_json(body).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    match import_pool_with_guards(&state, &req.name, req.force, &req.confirm, None).await {
        Ok(()) => json(
            StatusCode::OK,
            serde_json::json!({ "status": "pool imported", "pool": req.name }),
        ),
        Err((status, message)) => json(status, serde_json::json!({ "error": message })),
    }
}

pub async fn pool_detail_get(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
) -> Response {
    if !is_valid_pool_name(&pool) {
        return bad_request(&format!("invalid pool name {pool:?}"));
    }
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client.pool_health(&pool).await {
        Ok(h) => json(StatusCode::OK, serde_json::to_value(h).unwrap()),
        Err(e) => write_agent_error(&e),
    }
}

pub async fn pool_detail_delete(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !is_valid_pool_name(&pool) {
        return bad_request(&format!("invalid pool name {pool:?}"));
    }
    if query.get("confirm").map(String::as_str) != Some(pool.as_str()) {
        return bad_request("destroying a pool requires confirm=<pool name>");
    }
    let force = query.get("force").map(|v| v == "true").unwrap_or(false);
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Err(resp) = super::files::quiesce(&state, &pool, "pool-destroy").await {
        return resp;
    }
    let result = client.delete_pool(&pool, force).await;
    super::files::resume(&state, &pool, "pool-destroy").await;
    match result {
        Ok(()) => json(
            StatusCode::OK,
            serde_json::json!({ "status": "pool destroyed", "pool": pool }),
        ),
        Err(e) => write_agent_error(&e),
    }
}

pub async fn pool_health_get(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
) -> Response {
    if !is_valid_pool_name(&pool) {
        return bad_request("invalid pool name");
    }
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client.pool_health(&pool).await {
        Ok(h) => json(StatusCode::OK, serde_json::to_value(h).unwrap()),
        Err(e) => write_agent_error(&e),
    }
}

#[derive(Default, Deserialize)]
struct DevicesBody {
    #[serde(default)]
    disks: Vec<String>,
    #[serde(default)]
    topology: String,
    #[serde(default)]
    force: bool,
    #[serde(default, rename = "wipeConfirmed")]
    wipe_confirmed: Vec<String>,
}

pub async fn pool_devices_post(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    body: Body,
) -> Response {
    if !is_valid_pool_name(&pool) {
        return bad_request("invalid pool name");
    }
    let req: DevicesBody = match read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_pool(&state, &pool).await {
        return resp;
    }
    if let Err(e) = validate_add_disks(&state, &req.topology, &req.disks, &req.wipe_confirmed).await
    {
        return guard_error(e);
    }
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client
        .add_pool_vdev(&pool, &req.topology, &req.disks, req.force)
        .await
    {
        Ok(()) => {
            tracing::info!(
                "attached {} disk(s) to pool {} (topology {:?}, force {})",
                req.disks.len(),
                logsafe::field(&pool),
                logsafe::field(&req.topology),
                req.force
            );
            json(
                StatusCode::CREATED,
                serde_json::json!({
                    "status": "vdev added", "pool": pool,
                    "topology": req.topology, "disks": req.disks
                }),
            )
        }
        Err(e) => write_agent_error(&e),
    }
}

/// Refuse when the pool does not exist, mapping the reason to the same status a
/// sibling GET would: 503 when no agent is configured, the agent's own status
/// (`write_agent_error`, 502 on a transport failure) when `list_pools` fails,
/// and 404 for an unknown pool. A transient agent outage must not look like a
/// bad request.
#[allow(clippy::result_large_err)]
pub(crate) async fn require_pool(state: &AppState, name: &str) -> Result<(), Response> {
    let Some(client) = state.agent.clone() else {
        return Err(json(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({ "error": "agent client not configured" }),
        ));
    };
    match client.list_pools().await {
        Ok(pools) if pools.iter().any(|p| p.name == name) => Ok(()),
        Ok(_) => Err(json(
            StatusCode::NOT_FOUND,
            serde_json::json!({ "error": format!("pool {name:?} not found") }),
        )),
        Err(e) => Err(write_agent_error(&e)),
    }
}

// ---- Topology changes: RAIDZ expansion, spares, special vdev --------------

/// Read `zpool status` and refuse when a reflow, scrub or resilver is already
/// running. Fails closed when the pool health cannot be read.
// The Err variant is an axum `Response` (>128 bytes); the handlers return it
// directly, so a Box would ripple through every call site.
#[allow(clippy::result_large_err)]
async fn ensure_pool_idle(state: &AppState, pool: &str) -> Result<(), Response> {
    let client = match agent(state) {
        Ok(c) => c,
        Err(resp) => return Err(resp),
    };
    let health = match client.pool_health(pool).await {
        Ok(h) => h,
        Err(e) => return Err(write_agent_error(&e)),
    };
    if let Some(expand) = health.expand.as_ref().filter(|exp| exp.in_progress) {
        let vdev = if expand.vdev.is_empty() {
            "a RAIDZ vdev".to_string()
        } else {
            expand.vdev.clone()
        };
        return Err(json(
            StatusCode::CONFLICT,
            serde_json::json!({
                "error": format!(
                    "a RAIDZ expansion of {vdev} is already in progress on this pool; wait for it to finish"
                )
            }),
        ));
    }
    if crate::server::storage_schedules::scrub_in_progress(&health.scan) {
        return Err(json(
            StatusCode::CONFLICT,
            serde_json::json!({
                "error": "a scrub or resilver is running on this pool; wait for it to finish before changing its vdev layout"
            }),
        ));
    }
    Ok(())
}

/// Refuse only while a RAIDZ expansion is in progress. A replace is allowed
/// during a scrub or another resilver: it queues its own resilver and ZFS
/// supports replacing the second failed disk while the first rebuilds.
#[allow(clippy::result_large_err)]
async fn ensure_no_expansion(state: &AppState, pool: &str) -> Result<(), Response> {
    let client = match agent(state) {
        Ok(c) => c,
        Err(resp) => return Err(resp),
    };
    let health = match client.pool_health(pool).await {
        Ok(h) => h,
        Err(e) => return Err(write_agent_error(&e)),
    };
    if let Some(expand) = health.expand.as_ref().filter(|exp| exp.in_progress) {
        let vdev = if expand.vdev.is_empty() {
            "a RAIDZ vdev".to_string()
        } else {
            expand.vdev.clone()
        };
        return Err(json(
            StatusCode::CONFLICT,
            serde_json::json!({
                "error": format!(
                    "a RAIDZ expansion of {vdev} is already in progress on this pool; wait for it to finish before replacing a disk"
                )
            }),
        ));
    }
    Ok(())
}

#[derive(Default, Deserialize)]
struct ExpandRaidzBody {
    /// The top-level `raidzN-M` to expand. Empty selects the pool's only RAIDZ
    /// vdev; a pool with several RAIDZ vdevs must name one.
    #[serde(default)]
    vdev: String,
    #[serde(default)]
    disk: String,
    /// Must repeat the disk path; the expansion cannot be undone.
    #[serde(default)]
    confirm: String,
    #[serde(default)]
    force: bool,
    /// Disks whose existing signature the operator explicitly confirmed to
    /// wipe (same contract as pool create/add-vdev/attach/replace).
    #[serde(default, rename = "wipeConfirmed")]
    wipe_confirmed: Vec<String>,
}

/// `POST /api/volumes/zfs/{pool}/raidz/expand` — attach one disk to an
/// existing RAIDZ vdev (FR-STO-12).
///
/// `confirm` must equal the disk path: adding a disk to a RAIDZ vdev starts a
/// data reflow and there is no `zpool detach` for it.
pub async fn pool_raidz_expand_post(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    body: Body,
) -> Response {
    if !is_valid_pool_name(&pool) {
        return bad_request("invalid pool name");
    }
    let req: ExpandRaidzBody = match read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let disk = req.disk.trim().to_string();
    if !disk.starts_with("/dev/") {
        return bad_request(&format!(
            "disk {disk:?} must be an absolute path under /dev"
        ));
    }
    if req.confirm.trim() != disk {
        return bad_request(
            "expanding a RAIDZ vdev cannot be undone; repeat the disk path in confirm",
        );
    }
    if let Err(resp) = require_pool(&state, &pool).await {
        return resp;
    }
    if let Err(resp) = ensure_pool_idle(&state, &pool).await {
        return resp;
    }
    if let Err(e) = validate_add_disks_with_labels(
        &state,
        "single",
        std::slice::from_ref(&disk),
        &req.wipe_confirmed,
        &[],
        &[],
    )
    .await
    {
        return guard_error(e);
    }
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client
        .expand_raidz_vdev(&pool, req.vdev.trim(), &disk, req.force)
        .await
    {
        Ok(()) => {
            tracing::info!(
                "started raidz expansion of {} in pool {} with {}",
                logsafe::field(req.vdev.trim()),
                logsafe::field(&pool),
                logsafe::field(&disk)
            );
            json(
                StatusCode::ACCEPTED,
                serde_json::json!({
                    "status": "raidz expansion started", "pool": pool,
                    "vdev": req.vdev.trim(), "disk": disk
                }),
            )
        }
        Err(e) => write_agent_error(&e),
    }
}

#[derive(Default, Deserialize)]
struct SpareBody {
    #[serde(default)]
    disk: String,
    #[serde(default)]
    force: bool,
    #[serde(default, rename = "wipeConfirmed")]
    wipe_confirmed: Vec<String>,
}

/// `POST /api/volumes/zfs/{pool}/spares` — add a hot spare (FR-STO-13).
///
/// The siderolabs/zfs extension ships the `zed` binary but starts no ZED
/// service (only its pool-import service runs), so the spare is NOT activated
/// automatically; a failed disk must be replaced by hand.
pub async fn pool_spares_post(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    body: Body,
) -> Response {
    if !is_valid_pool_name(&pool) {
        return bad_request("invalid pool name");
    }
    let req: SpareBody = match read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let disk = req.disk.trim().to_string();
    if !disk.starts_with("/dev/") {
        return bad_request(&format!(
            "disk {disk:?} must be an absolute path under /dev"
        ));
    }
    if let Err(resp) = require_pool(&state, &pool).await {
        return resp;
    }
    if let Err(e) = validate_add_disks_with_labels(
        &state,
        "single",
        std::slice::from_ref(&disk),
        &req.wipe_confirmed,
        &[],
        &[],
    )
    .await
    {
        return guard_error(e);
    }
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client.add_pool_spare(&pool, &disk, req.force).await {
        Ok(()) => {
            tracing::info!(
                "added spare {} to pool {}",
                logsafe::field(&disk),
                logsafe::field(&pool)
            );
            json(
                StatusCode::CREATED,
                serde_json::json!({
                    "status": "spare added", "pool": pool, "disk": disk,
                    // The API health watcher consumes a spare only when the
                    // pool opted into auto-replace (FR-STO-13).
                    "autoActivated": false
                }),
            )
        }
        Err(e) => write_agent_error(&e),
    }
}

/// `GET /api/volumes/zfs/{pool}/spare-autoreplace` — read the per-pool opt-in
/// for hot-spare auto-activation (FR-STO-13, admin). A pool with no property
/// reads as OFF. The read is not audited; the corresponding PUT is.
pub async fn pool_spare_autoreplace_get(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
) -> Response {
    if !is_valid_pool_name(&pool) {
        return bad_request("invalid pool name");
    }
    if let Err(resp) = require_pool(&state, &pool).await {
        return resp;
    }
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client.spare_autoreplace(&pool).await {
        Ok(flag) => json(
            StatusCode::OK,
            serde_json::json!({
                "pool": pool,
                "property": crate::spare_autoreplace::AUTOREPLACE_PROPERTY,
                "enabled": flag.enabled,
            }),
        ),
        Err(e) => write_agent_error(&e),
    }
}

#[derive(Default, Deserialize)]
struct SpareAutoreplaceBody {
    #[serde(default)]
    enabled: Option<bool>,
}

/// `PUT /api/volumes/zfs/{pool}/spare-autoreplace` — set the per-pool opt-in
/// for hot-spare auto-activation (FR-STO-13, admin, audited).
pub async fn pool_spare_autoreplace_put(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    body: Body,
) -> Response {
    if !is_valid_pool_name(&pool) {
        return bad_request("invalid pool name");
    }
    let req: SpareAutoreplaceBody = match read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let Some(enabled) = req.enabled else {
        return bad_request("enabled (boolean) is required");
    };
    if let Err(resp) = require_pool(&state, &pool).await {
        return resp;
    }
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client.set_spare_autoreplace(&pool, enabled).await {
        Ok(()) => {
            tracing::info!(
                "set spare auto-replace on pool {} to {enabled}",
                logsafe::field(&pool)
            );
            json(
                StatusCode::OK,
                serde_json::json!({
                    "pool": pool,
                    "property": crate::spare_autoreplace::AUTOREPLACE_PROPERTY,
                    "enabled": enabled,
                }),
            )
        }
        Err(e) => write_agent_error(&e),
    }
}

/// `DELETE /api/volumes/zfs/{pool}/spares?disk=<path>` — remove an idle hot
/// spare (FR-STO-13).
pub async fn pool_spares_delete(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !is_valid_pool_name(&pool) {
        return bad_request("invalid pool name");
    }
    let disk = query.get("disk").map(|d| d.trim()).unwrap_or_default();
    if !disk.starts_with("/dev/") {
        return bad_request("a spare disk path under /dev is required");
    }
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client.remove_pool_spare(&pool, disk).await {
        Ok(()) => {
            tracing::info!(
                "removed spare {} from pool {}",
                logsafe::field(disk),
                logsafe::field(&pool)
            );
            json(
                StatusCode::OK,
                serde_json::json!({ "status": "spare removed", "pool": pool, "disk": disk }),
            )
        }
        Err(e) => write_agent_error(&e),
    }
}

/// `POST /api/volumes/zfs/{pool}/cache` — add an L2ARC cache device.
pub async fn pool_cache_post(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    body: Body,
) -> Response {
    if !is_valid_pool_name(&pool) {
        return bad_request("invalid pool name");
    }
    let req: SpareBody = match read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let disk = req.disk.trim().to_string();
    if !disk.starts_with("/dev/") {
        return bad_request(&format!(
            "disk {disk:?} must be an absolute path under /dev"
        ));
    }
    if let Err(resp) = require_pool(&state, &pool).await {
        return resp;
    }
    if let Err(e) = validate_add_disks_with_labels(
        &state,
        "single",
        std::slice::from_ref(&disk),
        &req.wipe_confirmed,
        &[],
        &[],
    )
    .await
    {
        return guard_error(e);
    }
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client.add_pool_cache(&pool, &disk, req.force).await {
        Ok(()) => {
            tracing::info!(
                "added cache device {} to pool {}",
                logsafe::field(&disk),
                logsafe::field(&pool)
            );
            json(
                StatusCode::CREATED,
                serde_json::json!({ "status": "cache added", "pool": pool, "disk": disk }),
            )
        }
        Err(e) => write_agent_error(&e),
    }
}

/// `DELETE /api/volumes/zfs/{pool}/cache?disk=/dev/...` — remove an L2ARC cache device.
pub async fn pool_cache_delete(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !is_valid_pool_name(&pool) {
        return bad_request("invalid pool name");
    }
    let disk = query.get("disk").map(|d| d.trim()).unwrap_or_default();
    if !disk.starts_with("/dev/") {
        return bad_request("a cache disk path under /dev is required");
    }
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client.remove_pool_cache(&pool, disk).await {
        Ok(()) => {
            tracing::info!(
                "removed cache device {} from pool {}",
                logsafe::field(disk),
                logsafe::field(&pool)
            );
            json(
                StatusCode::OK,
                serde_json::json!({ "status": "cache removed", "pool": pool, "disk": disk }),
            )
        }
        Err(e) => write_agent_error(&e),
    }
}

#[derive(Deserialize)]
struct ArcMaxBody {
    #[serde(rename = "maxBytes")]
    max_bytes: u64,
}

/// `GET /api/volumes/zfs/arc` — read ZFS ARC usage and configured limit.
pub async fn zfs_arc_get(State(state): State<Arc<AppState>>) -> Response {
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client.get_zfs_arc().await {
        Ok(limits) => json(StatusCode::OK, limits),
        Err(e) => write_agent_error(&e),
    }
}

/// `PUT /api/volumes/zfs/arc` — update `zfs_arc_max` at runtime.
pub async fn zfs_arc_put(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: ArcMaxBody = match read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client.set_zfs_arc_max(req.max_bytes).await {
        Ok(limits) => json(StatusCode::OK, limits),
        Err(e) => write_agent_error(&e),
    }
}

#[derive(Default, Deserialize)]
struct SpecialBody {
    #[serde(default)]
    disks: Vec<String>,
    /// Repeat the pool name when the data vdevs tolerate more than one
    /// failure (the special mirror tolerates only one).
    #[serde(default)]
    confirm: String,
    #[serde(default, rename = "wipeConfirmed")]
    wipe_confirmed: Vec<String>,
}

/// `POST /api/volumes/zfs/{pool}/special` — add a mirrored special vdev
/// (FR-STO-14).
///
/// Only a mirror of exactly two disks is accepted. When the data vdevs
/// tolerate more than one failure, `confirm` must equal the pool name, because
/// the special mirror has less redundancy than the data and losing it loses
/// the pool.
pub async fn pool_special_post(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    body: Body,
) -> Response {
    if !is_valid_pool_name(&pool) {
        return bad_request("invalid pool name");
    }
    let req: SpecialBody = match read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    if req.disks.len() != 2 {
        return bad_request("a special vdev must be a mirror of exactly two disks");
    }
    let disks: Vec<String> = req
        .disks
        .iter()
        .map(|disk| disk.trim().to_string())
        .collect();
    for disk in &disks {
        if !disk.starts_with("/dev/") {
            return bad_request(&format!(
                "disk {disk:?} must be an absolute path under /dev"
            ));
        }
    }
    if let Err(resp) = require_pool(&state, &pool).await {
        return resp;
    }
    if let Err(resp) = ensure_pool_idle(&state, &pool).await {
        return resp;
    }
    if let Err(e) =
        validate_add_disks_with_labels(&state, "mirror", &disks, &req.wipe_confirmed, &[], &[])
            .await
    {
        return guard_error(e);
    }
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client
        .add_pool_special(&pool, &disks, req.confirm.trim())
        .await
    {
        Ok(()) => {
            tracing::info!("added a special mirror to pool {}", logsafe::field(&pool));
            json(
                StatusCode::CREATED,
                serde_json::json!({
                    "status": "special vdev added", "pool": pool, "disks": disks
                }),
            )
        }
        Err(e) => write_agent_error(&e),
    }
}

/// Normalize a member the caller named into an absolute path.
///
/// The health response prints a member by its label: a bare node (`sdf`) for a
/// created pool, `/dev/disk/by-id/...` for an imported one, or a file path for
/// a file-backed drill pool. A bare name is only a single safe component (no
/// `/`, no traversal) and becomes `/dev/<name>`. An absolute path MUST start
/// with `/dev/` or `/var/mnt/` (the datasets root the agent and terminal both
/// see), and MUST NOT contain a `.`/`..` segment or control character. The
/// agent then re-checks it against the real `zpool status` member, so a caller
/// can never name an arbitrary path (FR-STO-16). Refusing here gives a 400
/// before any agent call.
fn normalize_member_path(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.starts_with("/dev/") || raw.starts_with("/var/mnt/") {
        let rest = raw
            .strip_prefix("/dev/")
            .or_else(|| raw.strip_prefix("/var/mnt/"))?;
        let safe = !rest.is_empty()
            && rest
                .split('/')
                .all(|part| !part.is_empty() && part != "." && part != "..")
            && !raw.chars().any(char::is_control);
        return if safe { Some(raw.to_string()) } else { None };
    }
    let safe = !raw.contains('/')
        && !raw.contains('\\')
        && raw != "."
        && raw != ".."
        && raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if safe {
        Some(format!("/dev/{raw}"))
    } else {
        None
    }
}

/// Require an absolute `/dev/...` path with no `.`/`..` segment or control
/// character. Used for a disk being written (replace/attach), where a bare
/// node is deliberately not accepted.
fn normalize_dev_path(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if !raw.starts_with("/dev/") {
        return None;
    }
    normalize_member_path(raw)
}

/// Whether the caller's path names this spare member. `zpool status` may print
/// a bare node (`sdf`) while the UI sends `/dev/sdf`; compare the final path
/// component, matching the agent's own spare lookup.
fn matches_spare_name(caller: &str, printed: &str) -> bool {
    let caller = caller.trim().trim_end_matches('/');
    let printed = printed.trim().trim_end_matches('/');
    caller == printed || caller.rsplit('/').next() == printed.rsplit('/').next()
}

/// Normalize one spare device name/path into the absolute `/dev/...` form the
/// agent's replace path requires. A bare node (`sdj`) is prefixed with `/dev/`
/// after checking it is a safe single component; a `/dev/...` path is
/// preserved (and validated) unchanged.
pub(crate) fn normalize_spare_device(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.starts_with("/dev/") {
        normalize_dev_path(raw)
    } else {
        normalize_member_path(raw).filter(|path| path.starts_with("/dev/"))
    }
}

/// The canonical `/dev/...` path the agent can write for a matched spare.
///
/// `zpool status` prints a spare by whatever its label stores: a bare node
/// (`sdf`) for a created pool or `/dev/...` (often `/dev/disk/by-id/...`) for an
/// imported one. The agent's replace path only accepts an absolute `/dev` path,
/// so a bare node is prefixed after confirming it is a safe single component.
/// The name the agent reported is authoritative and tried first; the caller's
/// path is only a normalized fallback, never forwarded verbatim.
fn spare_replace_path(caller: &str, printed: &str) -> Option<String> {
    normalize_spare_device(printed).or_else(|| normalize_dev_path(caller.trim()))
}

#[derive(Default, Deserialize)]
struct LogBody {
    #[serde(default)]
    disk: String,
    #[serde(default)]
    force: bool,
    #[serde(default, rename = "wipeConfirmed")]
    wipe_confirmed: Vec<String>,
}

/// `POST /api/volumes/zfs/{pool}/log` — add one whole disk as a separate log
/// (SLOG/ZIL) vdev (FR-STO-15).
///
/// A pool has at most one `logs` group; the agent refuses a second one. The
/// disk must be an absolute `/dev` path, and a RAIDZ expansion in flight is a
/// `409`.
pub async fn pool_log_post(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    body: Body,
) -> Response {
    if !is_valid_pool_name(&pool) {
        return bad_request("invalid pool name");
    }
    let req: LogBody = match read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let disk = req.disk.trim().to_string();
    if !disk.starts_with("/dev/") {
        return bad_request(&format!(
            "disk {disk:?} must be an absolute path under /dev"
        ));
    }
    if let Err(resp) = require_pool(&state, &pool).await {
        return resp;
    }
    if let Err(resp) = ensure_pool_idle(&state, &pool).await {
        return resp;
    }
    if let Err(e) = validate_add_disks_with_labels(
        &state,
        "single",
        std::slice::from_ref(&disk),
        &req.wipe_confirmed,
        &[],
        &[],
    )
    .await
    {
        return guard_error(e);
    }
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client.add_pool_log(&pool, &disk, req.force).await {
        Ok(()) => {
            tracing::info!(
                "added log vdev {} to pool {}",
                logsafe::field(&disk),
                logsafe::field(&pool)
            );
            json(
                StatusCode::CREATED,
                serde_json::json!({ "status": "log vdev added", "pool": pool, "disk": disk }),
            )
        }
        Err(e) => write_agent_error(&e),
    }
}

/// `DELETE /api/volumes/zfs/{pool}/log?disk=<path>` — remove a plain log vdev
/// (FR-STO-15). A non-log disk and a whole `mirror-N` log group are refused.
pub async fn pool_log_delete(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !is_valid_pool_name(&pool) {
        return bad_request("invalid pool name");
    }
    // The health endpoint reports a log member by the name its label stores: a
    // bare node (`sdf`) for a created pool, a `/dev/...` path for an imported
    // one. Accept either, prefixing `/dev/` for a bare node, so the page can
    // remove the member `zpool status` printed.
    let raw = query.get("disk").map(|d| d.trim()).unwrap_or_default();
    let disk = normalize_member_path(raw);
    let Some(disk) = disk else {
        return bad_request("a log disk path under /dev (or a bare device name) is required");
    };
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client.remove_pool_log(&pool, &disk).await {
        Ok(()) => {
            tracing::info!(
                "removed log vdev {} from pool {}",
                logsafe::field(&disk),
                logsafe::field(&pool)
            );
            json(
                StatusCode::OK,
                serde_json::json!({ "status": "log vdev removed", "pool": pool, "disk": disk }),
            )
        }
        Err(e) => write_agent_error(&e),
    }
}

// ---- Disk replacement and per-vdev lifecycle (FR-STO-16) ------------------

#[derive(Default, Deserialize)]
struct ReplaceBody {
    /// The failed member as `zpool status` prints it (a bare node or a
    /// `/dev/...` path).
    #[serde(default)]
    old: String,
    /// The replacement whole disk (`/dev/...`); empty replaces in place.
    #[serde(default)]
    new: String,
    /// Must repeat the pool name: replacing a disk rewrites the vdev.
    #[serde(default)]
    confirm: String,
    #[serde(default)]
    force: bool,
    /// Disks the operator explicitly accepted erasing (FR-STO-08). Required
    /// for a replacement disk that already carries a filesystem signature.
    #[serde(default, rename = "wipeConfirmed")]
    wipe_confirmed: Vec<String>,
}

/// `POST /api/volumes/zfs/{pool}/replace` — replace a failed member (FR-STO-16).
pub async fn pool_replace_post(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    body: Body,
) -> Response {
    if !is_valid_pool_name(&pool) {
        return bad_request("invalid pool name");
    }
    let req: ReplaceBody = match read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let Some(old) = normalize_member_path(&req.old) else {
        return bad_request("the failed disk must be a member name or an absolute /dev path");
    };
    if req.confirm.trim() != pool {
        return bad_request("replacing a disk requires confirm=<pool name>");
    }
    if let Err(resp) = require_pool(&state, &pool).await {
        return resp;
    }
    let raw_new = req.new.trim();
    let mut new_disk = String::new();
    let mut same_pool_spare = false;
    if !raw_new.is_empty() {
        // A hot spare of THIS pool is a legitimate replace target even though
        // `zpool status` lists it as a pool member and it carries a ZFS label.
        // Resolve it from the agent's own health, never from the client: only a
        // spare this pool reports may skip the FR-STO-08 add-disk guard.
        let client = match agent(&state) {
            Ok(c) => c,
            Err(resp) => return resp,
        };
        let health = match client.pool_health(&pool).await {
            Ok(h) => h,
            Err(e) => return write_agent_error(&e),
        };
        if let Some(spare) = health
            .spares
            .iter()
            .find(|spare| matches_spare_name(raw_new, &spare.name))
        {
            if !spare.state.eq_ignore_ascii_case("AVAIL") {
                return bad_request(&format!(
                    "spare {} is not available (state {}); it cannot replace a failed disk",
                    spare.name, spare.state
                ));
            }
            // Forward a canonical `/dev/...` path: the agent writes an absolute
            // device path, but `zpool status` may report the spare as a bare
            // node. The caller's path is reused only after it normalizes.
            let Some(path) = spare_replace_path(raw_new, &spare.name) else {
                return bad_request(&format!("spare {} has no usable /dev path", spare.name));
            };
            new_disk = path;
            same_pool_spare = true;
        } else {
            let Some(disk) = normalize_dev_path(raw_new) else {
                return bad_request(&format!(
                    "disk {raw_new:?} must be an absolute path under /dev"
                ));
            };
            new_disk = disk;
        }
    }
    // A replacement disk is written, so it must pass the SAME FR-STO-08 guard
    // as add-vdev: a whole disk the node reported usable, in no active/exported
    // pool, and no ZFS label. A disk with another filesystem needs the wipe
    // confirmation. An in-place replace (empty `new`) writes no new disk, and a
    // resolved same-pool AVAIL spare is exempt (the agent verifies it again).
    if !new_disk.is_empty() && !same_pool_spare {
        if let Err(e) = validate_add_disks(
            &state,
            "single",
            std::slice::from_ref(&new_disk),
            &req.wipe_confirmed,
        )
        .await
        {
            return guard_error(e);
        }
    }
    if let Err(resp) = ensure_no_expansion(&state, &pool).await {
        return resp;
    }
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client
        .replace_pool_disk(&pool, &old, &new_disk, req.force)
        .await
    {
        Ok(()) => {
            tracing::info!(
                "started replacement of {} in pool {} with {:?}",
                logsafe::field(&old),
                logsafe::field(&pool),
                logsafe::field(&new_disk)
            );
            json(
                StatusCode::ACCEPTED,
                serde_json::json!({
                    "status": "replacement started", "pool": pool,
                    "old": old, "new": new_disk
                }),
            )
        }
        Err(e) => write_agent_error(&e),
    }
}

#[derive(Default, Deserialize)]
struct OfflineBody {
    #[serde(default)]
    disk: String,
    #[serde(default)]
    temporary: bool,
}

/// `POST /api/volumes/zfs/{pool}/offline` — take a member offline (FR-STO-16).
pub async fn pool_offline_post(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    body: Body,
) -> Response {
    if !is_valid_pool_name(&pool) {
        return bad_request("invalid pool name");
    }
    let req: OfflineBody = match read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let Some(disk) = normalize_member_path(&req.disk) else {
        return bad_request("a disk name or an absolute /dev path is required");
    };
    if let Err(resp) = require_pool(&state, &pool).await {
        return resp;
    }
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client.offline_pool_disk(&pool, &disk, req.temporary).await {
        Ok(()) => {
            tracing::info!(
                "took {} offline in pool {}",
                logsafe::field(&disk),
                logsafe::field(&pool)
            );
            json(
                StatusCode::OK,
                serde_json::json!({ "status": "disk offline", "pool": pool, "disk": disk }),
            )
        }
        Err(e) => write_agent_error(&e),
    }
}

#[derive(Default, Deserialize)]
struct OnlineBody {
    #[serde(default)]
    disk: String,
    #[serde(default)]
    expand: bool,
}

/// `POST /api/volumes/zfs/{pool}/online` — bring a member online (FR-STO-16).
pub async fn pool_online_post(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    body: Body,
) -> Response {
    if !is_valid_pool_name(&pool) {
        return bad_request("invalid pool name");
    }
    let req: OnlineBody = match read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let Some(disk) = normalize_member_path(&req.disk) else {
        return bad_request("a disk name or an absolute /dev path is required");
    };
    if let Err(resp) = require_pool(&state, &pool).await {
        return resp;
    }
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client.online_pool_disk(&pool, &disk, req.expand).await {
        Ok(()) => {
            tracing::info!(
                "brought {} online in pool {}",
                logsafe::field(&disk),
                logsafe::field(&pool)
            );
            json(
                StatusCode::OK,
                serde_json::json!({ "status": "disk online", "pool": pool, "disk": disk }),
            )
        }
        Err(e) => write_agent_error(&e),
    }
}

#[derive(Default, Deserialize)]
struct AttachBody {
    /// The mirror vdev to attach to; a single-disk vdev converts to a mirror.
    #[serde(default)]
    vdev: String,
    #[serde(default)]
    disk: String,
    /// Must repeat the pool name: the new disk is written and a resilver starts.
    #[serde(default)]
    confirm: String,
    #[serde(default)]
    force: bool,
    /// Disks the operator explicitly accepted erasing (FR-STO-08).
    #[serde(default, rename = "wipeConfirmed")]
    wipe_confirmed: Vec<String>,
}

/// `POST /api/volumes/zfs/{pool}/attach` — attach a disk to a mirror vdev
/// (FR-STO-16).
pub async fn pool_attach_post(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    body: Body,
) -> Response {
    if !is_valid_pool_name(&pool) {
        return bad_request("invalid pool name");
    }
    let req: AttachBody = match read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let Some(disk) = normalize_dev_path(&req.disk) else {
        return bad_request(&format!(
            "disk {:?} must be an absolute path under /dev",
            req.disk.trim()
        ));
    };
    if req.confirm.trim() != pool {
        return bad_request("attaching a disk to a mirror requires confirm=<pool name>");
    }
    if let Err(resp) = require_pool(&state, &pool).await {
        return resp;
    }
    // The attached disk is written, so it must pass the SAME FR-STO-08 guard as
    // add-vdev: usable whole disk, no pool, no ZFS label, and a filesystem
    // signature needs the wipe confirmation.
    if let Err(e) = validate_add_disks(
        &state,
        "single",
        std::slice::from_ref(&disk),
        &req.wipe_confirmed,
    )
    .await
    {
        return guard_error(e);
    }
    if let Err(resp) = ensure_pool_idle(&state, &pool).await {
        return resp;
    }
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client
        .attach_pool_disk(&pool, req.vdev.trim(), &disk, req.force)
        .await
    {
        Ok(()) => {
            tracing::info!(
                "attached {} to {} in pool {}",
                logsafe::field(&disk),
                logsafe::field(req.vdev.trim()),
                logsafe::field(&pool)
            );
            json(
                StatusCode::ACCEPTED,
                serde_json::json!({
                    "status": "disk attached", "pool": pool,
                    "vdev": req.vdev.trim(), "disk": disk
                }),
            )
        }
        Err(e) => write_agent_error(&e),
    }
}

#[derive(Default, Deserialize)]
struct DetachBody {
    #[serde(default)]
    disk: String,
    /// Must repeat the pool name: detaching removes a mirror replica.
    #[serde(default)]
    confirm: String,
}

/// `POST /api/volumes/zfs/{pool}/detach` — detach a disk from a mirror
/// (FR-STO-16).
pub async fn pool_detach_post(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    body: Body,
) -> Response {
    if !is_valid_pool_name(&pool) {
        return bad_request("invalid pool name");
    }
    let req: DetachBody = match read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let Some(disk) = normalize_member_path(&req.disk) else {
        return bad_request("a disk name or an absolute /dev path is required");
    };
    if req.confirm.trim() != pool {
        return bad_request("detaching a mirror disk requires confirm=<pool name>");
    }
    if let Err(resp) = require_pool(&state, &pool).await {
        return resp;
    }
    if let Err(resp) = ensure_pool_idle(&state, &pool).await {
        return resp;
    }
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client.detach_pool_disk(&pool, &disk).await {
        Ok(()) => {
            tracing::info!(
                "detached {} from pool {}",
                logsafe::field(&disk),
                logsafe::field(&pool)
            );
            json(
                StatusCode::OK,
                serde_json::json!({ "status": "disk detached", "pool": pool, "disk": disk }),
            )
        }
        Err(e) => write_agent_error(&e),
    }
}

pub(crate) async fn validate_add_disks(
    state: &AppState,
    topology: &str,
    disks: &[String],
    wipe_confirmed: &[String],
) -> Result<(), (StatusCode, String)> {
    validate_add_disks_with_labels(state, topology, disks, wipe_confirmed, &[], &[]).await
}

pub(crate) async fn validate_add_disks_with_labels(
    state: &AppState,
    topology: &str,
    disks: &[String],
    wipe_confirmed: &[String],
    allow_zfs_labels: &[String],
    expected_disks: &[crate::setup::ConsentDisk],
) -> Result<(), (StatusCode, String)> {
    let bad = |message: String| (StatusCode::BAD_REQUEST, message);
    let norm = topology.trim().to_ascii_lowercase();
    let Some(minimum) = vdev_minimum_disks(&norm) else {
        return Err(bad(format!(
            "unsupported topology {topology:?} (supported: single, mirror, raidz1, raidz2, raidz3)"
        )));
    };
    if disks.is_empty() {
        return Err(bad("select at least one disk".into()));
    }
    if disks.len() < minimum {
        return Err(bad(format!(
            "topology {norm:?} needs at least {minimum} disks, got {}",
            disks.len()
        )));
    }

    let talos = state.talos.clone().ok_or_else(|| {
        bad("cannot list the node's disks: Talos client not configured".to_string())
    })?;
    let discovered = talos
        .get_discovered_volumes()
        .await
        .map_err(|e| bad(format!("cannot list the node's disks: {e}")))?;
    let usable: std::collections::HashSet<String> = discovered
        .iter()
        .filter(|d| !d.system_disk)
        .map(|d| d.device_name.clone())
        .collect();

    // Fail closed: if ownership or signatures cannot be read we cannot prove
    // the disks are free, and these operations are irreversible.
    let signatures = talos
        .get_discovered_signatures()
        .await
        .map_err(|e| bad(format!("cannot verify disk contents: {e}")))?;

    let mut in_pool = HashMap::new();
    if let Some(client) = state.agent.clone() {
        let pools = client.list_pools_strict().await.map_err(|e| {
            let (status, message) = agent_failure(&e);
            (status, format!("cannot verify disk ownership: {message}"))
        })?;
        for p in pools {
            if p.disks.is_empty() {
                return Err((
                    StatusCode::BAD_GATEWAY,
                    format!(
                        "cannot verify disk ownership: existing pool {:?} has no readable member disks",
                        p.name
                    ),
                ));
            }
            for d in p.disks {
                if let Some(whole) = whole_disk_path(&d) {
                    in_pool.entry(whole).or_insert_with(|| p.name.clone());
                }
                in_pool.insert(d, p.name.clone());
            }
        }
    }

    validate_disk_selection_with(
        disks,
        &usable,
        &in_pool,
        &signatures,
        wipe_confirmed,
        allow_zfs_labels,
    )
    .map_err(bad)?;
    // Revalidate the guided-setup consent binding against this same fresh
    // discovery, right before the agent create call.
    for expected in expected_disks {
        let key = super::setup::canonical_disk_key(&expected.device);
        let Some(found) = discovered.iter().find(|d| {
            d.device_name == expected.device
                || super::setup::canonical_disk_key(&d.device_name) == key
        }) else {
            return Err(bad(format!(
                "disk {} is no longer present; re-run POST /api/setup/plan",
                expected.device
            )));
        };
        if found.system_disk || found.cdrom {
            return Err(bad(format!(
                "disk {} is no longer available for a pool; re-run POST /api/setup/plan",
                expected.device
            )));
        }
        if found.serial != expected.serial {
            return Err(bad(format!(
                "disk {} serial changed since planning (planned {:?}, found {:?}); re-run POST /api/setup/plan",
                expected.device, expected.serial, found.serial
            )));
        }
        if found.size != expected.size {
            return Err(bad(format!(
                "disk {} size changed since planning (planned {} bytes, found {} bytes); re-run POST /api/setup/plan",
                expected.device, expected.size, found.size
            )));
        }
    }
    Ok(())
}

// ---- Datasets ------------------------------------------------------------

#[derive(Default, Deserialize)]
struct CreateDatasetBody {
    #[serde(default)]
    pool: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    options: HashMap<String, String>,
    /// One-time passphrase for a `keyformat=passphrase` create. Never
    /// persisted; travels once to the agent and is fed to `zfs create` on
    /// stdin. Never logged or echoed.
    #[serde(default)]
    passphrase: Option<String>,
}

pub async fn datasets_get(State(state): State<Arc<AppState>>) -> Response {
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client.list_datasets().await {
        Ok(datasets) => json(StatusCode::OK, serde_json::to_value(datasets).unwrap()),
        Err(e) => write_agent_error(&e),
    }
}

/// Validate a dataset path, its pool, existence and lock state before any
/// lifecycle mutation. Mirrors the share/app locked-dataset preflight
/// (FR-ENC-09): a locked dataset is refused with an actionable message and a
/// dataset that cannot be verified is never mutated blind.
#[allow(clippy::result_large_err)]
async fn require_mutable_dataset(
    state: &AppState,
    client: &crate::agent::Client,
    name: &str,
) -> Result<(), Response> {
    if let Err(e) = validate_dataset_path(name) {
        return Err(bad_request(&e));
    }
    let pool = name.split('/').next().unwrap_or_default();
    require_pool(state, pool).await?;
    let datasets = match client.list_datasets().await {
        Ok(datasets) => datasets,
        Err(e) => return Err(write_agent_error(&e)),
    };
    let Some(dataset) = datasets.iter().find(|dataset| dataset.name == name) else {
        return Err(json(
            StatusCode::NOT_FOUND,
            serde_json::json!({ "error": format!("dataset {name:?} not found") }),
        ));
    };
    if crate::dataset_encryption::dataset_is_locked(dataset) {
        return Err(bad_request(&format!(
            "dataset {name} is encrypted and locked. Unlock it (Encryption → Unlock) before changing it; ZFS cannot change a locked dataset"
        )));
    }
    Ok(())
}

/// The read-only form of [`require_mutable_dataset`]: a locked dataset can
/// still list its snapshots (FR-STO-18), so only validate the name, pool and
/// existence for GET routes.
#[allow(clippy::result_large_err)]
async fn require_readable_dataset(
    state: &AppState,
    client: &crate::agent::Client,
    name: &str,
) -> Result<(), Response> {
    if let Err(e) = validate_dataset_path(name) {
        return Err(bad_request(&e));
    }
    let pool = name.split('/').next().unwrap_or_default();
    require_pool(state, pool).await?;
    let datasets = match client.list_datasets().await {
        Ok(datasets) => datasets,
        Err(e) => return Err(write_agent_error(&e)),
    };
    if !datasets.iter().any(|dataset| dataset.name == name) {
        return Err(json(
            StatusCode::NOT_FOUND,
            serde_json::json!({ "error": format!("dataset {name:?} not found") }),
        ));
    }
    Ok(())
}

#[derive(Default, Deserialize)]
struct UpdateDatasetBody {
    #[serde(default)]
    options: HashMap<String, String>,
}

/// `PUT /api/datasets/{name}` — edit the allow-listed dataset properties
/// (FR-STO-17). Admin-only, audited as an unsafe request.
pub async fn datasets_put(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    body: Body,
) -> Response {
    let req: UpdateDatasetBody = match read_json(body).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    if let Err(e) = validate_dataset_update_options(&req.options) {
        return bad_request(&e);
    }
    let client = match agent(&state) {
        Ok(client) => client,
        Err(resp) => return resp,
    };
    let _guard = lock_dataset(&name).await;
    if let Err(resp) = require_mutable_dataset(&state, &client, &name).await {
        return resp;
    }
    match client.update_dataset_properties(&name, &req.options).await {
        Ok(()) => {
            tracing::info!("updated dataset properties for {}", logsafe::field(&name));
            json(
                StatusCode::OK,
                serde_json::json!({ "status": "dataset properties updated", "name": name }),
            )
        }
        Err(e) => write_agent_error(&e),
    }
}

/// `GET /api/datasets/{name}/snapshots` — snapshots with exact sizes, holds,
/// clones and schedule ownership (FR-STO-18/19).
pub async fn datasets_snapshots_get(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Response {
    let client = match agent(&state) {
        Ok(client) => client,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_readable_dataset(&state, &client, &name).await {
        return resp;
    }
    match client.snapshot_details(&name).await {
        Ok(details) => json(StatusCode::OK, serde_json::to_value(details).unwrap()),
        Err(e) => write_agent_error(&e),
    }
}

#[derive(Default, Deserialize)]
struct CreateSnapshotBody {
    #[serde(default)]
    name: String,
}

/// `POST /api/datasets/{name}/snapshots` — create a manual snapshot
/// (FR-STO-18).
pub async fn datasets_snapshots_post(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    body: Body,
) -> Response {
    let req: CreateSnapshotBody = match read_json(body).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    if let Err(e) = validate_snapshot_name(&req.name) {
        return bad_request(&e);
    }
    let client = match agent(&state) {
        Ok(client) => client,
        Err(resp) => return resp,
    };
    let _guard = lock_dataset(&name).await;
    if let Err(resp) = require_mutable_dataset(&state, &client, &name).await {
        return resp;
    }
    match client.create_snapshot(&name, &req.name).await {
        Ok(()) => {
            tracing::info!(
                "created snapshot {}@{}",
                logsafe::field(&name),
                logsafe::field(&req.name)
            );
            json(
                StatusCode::CREATED,
                serde_json::json!({ "status": "snapshot created", "name": name, "snapshot": req.name }),
            )
        }
        Err(e) => write_agent_error(&e),
    }
}

/// `DELETE /api/datasets/{name}/snapshots/{snapshot}?confirm=<dataset@snap>` —
/// destroy one snapshot. A hold or clone is refused by the agent with a clear
/// reason (FR-STO-20).
pub async fn datasets_snapshots_delete(
    State(state): State<Arc<AppState>>,
    Path((name, snapshot)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Err(e) = validate_snapshot_name(&snapshot) {
        return bad_request(&e);
    }
    let full = format!("{name}@{snapshot}");
    if query.get("confirm").map(String::as_str) != Some(full.as_str()) {
        return bad_request(&format!("destroying a snapshot requires confirm={full}"));
    }
    let client = match agent(&state) {
        Ok(client) => client,
        Err(resp) => return resp,
    };
    let _guard = lock_dataset(&name).await;
    if let Err(resp) = require_mutable_dataset(&state, &client, &name).await {
        return resp;
    }
    match client.destroy_snapshot(&name, &snapshot).await {
        Ok(()) => {
            tracing::info!("destroyed snapshot {}", logsafe::field(&full));
            json(
                StatusCode::OK,
                serde_json::json!({ "status": "snapshot destroyed", "name": name, "snapshot": snapshot }),
            )
        }
        Err(e) => write_agent_error(&e),
    }
}

#[derive(Default, Deserialize)]
struct SnapshotTagBody {
    #[serde(default)]
    tag: String,
}

/// `POST /api/datasets/{name}/snapshots/{snapshot}/hold` — hold a snapshot
/// (FR-STO-18).
pub async fn datasets_snapshot_hold_post(
    State(state): State<Arc<AppState>>,
    Path((name, snapshot)): Path<(String, String)>,
    body: Body,
) -> Response {
    let req: SnapshotTagBody = match read_json(body).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    if let Err(e) = validate_hold_tag(&req.tag) {
        return bad_request(&e);
    }
    if let Err(e) = validate_snapshot_name(&snapshot) {
        return bad_request(&e);
    }
    let client = match agent(&state) {
        Ok(client) => client,
        Err(resp) => return resp,
    };
    let _guard = lock_dataset(&name).await;
    if let Err(resp) = require_mutable_dataset(&state, &client, &name).await {
        return resp;
    }
    match client.hold_snapshot(&name, &snapshot, &req.tag).await {
        Ok(()) => json(
            StatusCode::OK,
            serde_json::json!({ "status": "snapshot held", "name": name, "snapshot": snapshot, "tag": req.tag }),
        ),
        Err(e) => write_agent_error(&e),
    }
}

/// `POST /api/datasets/{name}/snapshots/{snapshot}/release` — release a hold.
pub async fn datasets_snapshot_release_post(
    State(state): State<Arc<AppState>>,
    Path((name, snapshot)): Path<(String, String)>,
    body: Body,
) -> Response {
    let req: SnapshotTagBody = match read_json(body).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    if let Err(e) = validate_hold_tag(&req.tag) {
        return bad_request(&e);
    }
    if let Err(e) = validate_snapshot_name(&snapshot) {
        return bad_request(&e);
    }
    let client = match agent(&state) {
        Ok(client) => client,
        Err(resp) => return resp,
    };
    let _guard = lock_dataset(&name).await;
    if let Err(resp) = require_mutable_dataset(&state, &client, &name).await {
        return resp;
    }
    match client.release_snapshot(&name, &snapshot, &req.tag).await {
        Ok(()) => json(
            StatusCode::OK,
            serde_json::json!({ "status": "snapshot released", "name": name, "snapshot": snapshot, "tag": req.tag }),
        ),
        Err(e) => write_agent_error(&e),
    }
}

#[derive(Default, Deserialize)]
struct RollbackDatasetBody {
    #[serde(default)]
    snapshot: String,
    #[serde(default)]
    confirm: String,
    #[serde(default, rename = "destroyNewer")]
    destroy_newer: bool,
    /// Explicit acknowledgement that an enabled share currently serves the
    /// dataset (FR-STO-19). Without it a rollback on a shared dataset is 409.
    #[serde(default, rename = "acknowledgeWriters")]
    acknowledge_writers: bool,
}

/// `POST /api/datasets/{name}/rollback` — typed-confirmation rollback
/// (FR-STO-19). The agent refuses newer schedule-owned/held/cloned snapshots
/// even when `destroyNewer` is set.
pub async fn datasets_rollback_post(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    body: Body,
) -> Response {
    let req: RollbackDatasetBody = match read_json(body).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    if let Err(e) = validate_snapshot_name(&req.snapshot) {
        return bad_request(&e);
    }
    if req.confirm != req.snapshot {
        return bad_request(&format!(
            "rolling back requires confirm={} (the exact snapshot name)",
            req.snapshot
        ));
    }
    let client = match agent(&state) {
        Ok(client) => client,
        Err(resp) => return resp,
    };
    // Serialize the whole check-then-act sequence (mutable check, writer
    // check, GUID capture/re-verification, quiesce and the agent rollback)
    // under the per-dataset API lock, matching destroy_dataset_internal.
    let _guard = lock_dataset(&name).await;
    if let Err(resp) = require_mutable_dataset(&state, &client, &name).await {
        return resp;
    }
    if let Err(resp) =
        require_rollback_writers(&state, &client, &name, req.acknowledge_writers).await
    {
        return resp;
    }
    let datasets = match client.list_datasets().await {
        Ok(datasets) => datasets,
        Err(e) => return write_agent_error(&e),
    };
    let Some(target) = datasets.iter().find(|d| d.name == name).cloned() else {
        return json(
            StatusCode::NOT_FOUND,
            serde_json::json!({ "error": format!("dataset {name} does not exist") }),
        );
    };
    let expected_guid = target.guid.clone();
    if let Err(resp) = super::files::quiesce(&state, &name, "rollback").await {
        return resp;
    }
    // Re-verify the dataset generation immediately before the agent call; on
    // any verification failure the quiesce marker must be cleared.
    let verify: Result<(), Response> = match client.list_datasets().await {
        Err(e) => Err(write_agent_error(&e)),
        Ok(current) => match current.iter().find(|d| d.name == name) {
            None => Err(json(
                StatusCode::CONFLICT,
                serde_json::json!({
                    "error": format!("dataset {name} disappeared; retry the request")
                }),
            )),
            Some(current_target)
                if !expected_guid.is_empty() && current_target.guid != expected_guid =>
            {
                Err(json(
                    StatusCode::CONFLICT,
                    serde_json::json!({
                        "error": format!("dataset {name} changed or was recreated; retry the request")
                    }),
                ))
            }
            Some(_) => Ok(()),
        },
    };
    if let Err(resp) = verify {
        super::files::resume(&state, &name, "rollback").await;
        return resp;
    }
    let result = client
        .rollback_snapshot_checked(
            &name,
            &req.snapshot,
            req.destroy_newer,
            req.acknowledge_writers,
        )
        .await;
    super::files::resume(&state, &name, "rollback").await;
    match result {
        Ok(()) => {
            tracing::info!(
                "rolled back {} to snapshot {} (destroyNewer={})",
                logsafe::field(&name),
                logsafe::field(&req.snapshot),
                req.destroy_newer
            );
            json(
                StatusCode::OK,
                serde_json::json!({
                    "status": "rolled back",
                    "name": name,
                    "snapshot": req.snapshot,
                    "destroyNewer": req.destroy_newer,
                    "acknowledgeWriters": req.acknowledge_writers
                }),
            )
        }
        Err(e) => write_agent_error(&e),
    }
}

#[derive(Default, Deserialize)]
struct CloneDatasetBody {
    #[serde(default)]
    snapshot: String,
    #[serde(default)]
    target: String,
}

/// Whether a dataset **or zvol** already uses `name`. `list_datasets` is
/// filesystem-only, so a zvol target would otherwise reach `zfs clone` and be
/// reported as a redacted agent failure instead of a conflict.
async fn dataset_or_zvol_exists(
    client: &crate::agent::Client,
    name: &str,
) -> Result<bool, crate::agent::AgentError> {
    if client
        .list_datasets()
        .await?
        .iter()
        .any(|dataset| dataset.name == name)
    {
        return Ok(true);
    }
    Ok(client
        .list_zvols()
        .await?
        .iter()
        .any(|zvol| zvol.name == name))
}

/// `POST /api/datasets/{name}/clone` — clone a snapshot to a new dataset in
/// the same pool (FR-STO-20).
pub async fn datasets_clone_post(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    body: Body,
) -> Response {
    let req: CloneDatasetBody = match read_json(body).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    if let Err(e) = validate_snapshot_name(&req.snapshot) {
        return bad_request(&e);
    }
    if let Err(e) = validate_clone_target(&name, &req.target) {
        return bad_request(&e);
    }
    let client = match agent(&state) {
        Ok(client) => client,
        Err(resp) => return resp,
    };
    // Refuse an existing target before taking locks: `zfs clone` would fail
    // with a redacted 500, and a same-name target is already rejected by
    // `validate_clone_target` (locking it twice would deadlock).
    match dataset_or_zvol_exists(&client, &req.target).await {
        Ok(true) => {
            return json(
                StatusCode::CONFLICT,
                serde_json::json!({ "error": format!("clone target {:?} already exists", req.target) }),
            );
        }
        Ok(false) => {}
        Err(e) => return write_agent_error(&e),
    }
    let (first, second) = if name <= req.target {
        (&name, &req.target)
    } else {
        (&req.target, &name)
    };
    let _first = lock_dataset(first).await;
    let _second = lock_dataset(second).await;
    // Re-check under the target lock: another writer may have created it
    // between the preflight and this point.
    match dataset_or_zvol_exists(&client, &req.target).await {
        Ok(true) => {
            return json(
                StatusCode::CONFLICT,
                serde_json::json!({ "error": format!("clone target {:?} already exists", req.target) }),
            );
        }
        Ok(false) => {}
        Err(e) => return write_agent_error(&e),
    }
    if let Err(resp) = require_mutable_dataset(&state, &client, &name).await {
        return resp;
    }
    match client
        .clone_snapshot(&name, &req.snapshot, &req.target)
        .await
    {
        Ok(()) => {
            tracing::info!(
                "cloned {}@{} to {}",
                logsafe::field(&name),
                logsafe::field(&req.snapshot),
                logsafe::field(&req.target)
            );
            json(
                StatusCode::CREATED,
                serde_json::json!({ "status": "clone created", "name": name, "snapshot": req.snapshot, "target": req.target }),
            )
        }
        Err(e) => write_agent_error(&e),
    }
}

/// `POST /api/datasets/{name}/promote` — promote a clone dataset
/// (FR-STO-20).
pub async fn datasets_promote_post(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Response {
    let client = match agent(&state) {
        Ok(client) => client,
        Err(resp) => return resp,
    };
    let _guard = lock_dataset(&name).await;
    if let Err(resp) = require_mutable_dataset(&state, &client, &name).await {
        return resp;
    }
    let datasets = match client.list_datasets().await {
        Ok(datasets) => datasets,
        Err(e) => return write_agent_error(&e),
    };
    let Some(dataset) = datasets.iter().find(|dataset| dataset.name == name) else {
        return json(
            StatusCode::NOT_FOUND,
            serde_json::json!({ "error": format!("dataset {name:?} not found") }),
        );
    };
    let origin = dataset.origin.trim();
    if origin.is_empty() || origin == "-" {
        return json(
            StatusCode::CONFLICT,
            serde_json::json!({ "error": format!("dataset {name} is not a clone; only a dataset created by `clone` can be promoted") }),
        );
    }
    // Promoting an encrypted clone moves the ZFS encryption root, while the
    // key Secret is still named/annotated for the old root (FR-ENC-09). Refuse
    // until the Secret migration ships; documented in dataset-encryption.md.
    if !dataset.encryption.is_empty() && dataset.encryption != "off" && dataset.encryption != "-" {
        return json(
            StatusCode::CONFLICT,
            serde_json::json!({ "error": format!("dataset {name} is encrypted; promoting it would move the encryption root before the key Secret can be migrated. Keep it as a clone until Secret migration ships, or destroy and re-clone from an unencrypted parent (see docs/dataset-encryption.md)") }),
        );
    }
    if let Err(resp) = super::files::quiesce(&state, &name, "promote").await {
        return resp;
    }
    let result = client.promote_dataset(&name).await;
    super::files::resume(&state, &name, "promote").await;
    match result {
        Ok(()) => {
            tracing::info!("promoted clone dataset {}", logsafe::field(&name));
            json(
                StatusCode::OK,
                serde_json::json!({ "status": "clone promoted", "name": name }),
            )
        }
        Err(e) => write_agent_error(&e),
    }
}

/// Serializes encrypted creates so the "dataset absent / Secret absent" checks
/// and the two writes cannot interleave. The API runs one replica, but a
/// second create for the same name must still see the first one's Secret.
static DATASET_CREATE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Create a plain (unencrypted) dataset while the caller holds
/// `lock_dataset(full)`. The lock is passed as a proof token rather than
/// acquired here because the mutex is not reentrant: callers that need to run
/// follow-up steps (folder create captures the GUID and provisions ownership)
/// hold the same guard across create → capture → provision.
///
/// Callers are responsible for validating the pool/name/options and checking
/// that the pool exists before calling this core.
pub(crate) async fn create_dataset_locked(
    state: &AppState,
    _guard: &tokio::sync::OwnedMutexGuard<()>,
    pool: &str,
    name: &str,
    options: &HashMap<String, String>,
) -> Result<(), (StatusCode, String)> {
    let client = state.agent.clone().ok_or((
        StatusCode::BAD_GATEWAY,
        "agent client not configured".to_string(),
    ))?;
    client
        .create_dataset(pool, name, options)
        .await
        .map_err(|e| agent_error_pair(&e))?;
    tracing::info!(
        "created dataset {}/{}",
        logsafe::field(pool),
        logsafe::field(name)
    );
    Ok(())
}

pub async fn datasets_post(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: CreateDatasetBody = match read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    if !is_valid_pool_name(&req.pool) {
        return bad_request(&format!("invalid pool name {:?}", req.pool));
    }
    if let Err(e) = validate_dataset_name(&req.name) {
        return bad_request(&e);
    }
    if let Err(e) = validate_dataset_create_options(&req.options) {
        return bad_request(&e);
    }
    let plan = match dataset_encryption::parse_plan(&req.options) {
        Ok(plan) => plan,
        Err(e) => return bad_request(&e),
    };
    // Fail closed on stray secret material: a passphrase is only meaningful for
    // a passphrase-keyed create. Silently dropping it for a raw-key or
    // unencrypted create would hide a client bug and discard the operator's
    // input.
    if req.passphrase.as_deref().is_some_and(|p| !p.is_empty())
        && plan.as_ref().map(|p| p.key_format) != Some(KeyFormat::Passphrase)
    {
        return bad_request(
            "a passphrase is only accepted for a keyformat=passphrase encrypted dataset",
        );
    }
    let full = format!("{}/{}", req.pool, req.name);
    // Hold this for the whole check → Secret → create sequence. The agent
    // locks the same name too, so a destroy cannot race the create.
    let _guard = lock_dataset(&full).await;
    if let Err(resp) = require_pool(&state, &req.pool).await {
        return resp;
    }
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };

    let Some(plan) = plan else {
        return match create_dataset_locked(&state, &_guard, &req.pool, &req.name, &req.options)
            .await
        {
            Ok(()) => json(
                StatusCode::CREATED,
                serde_json::json!({ "status": "dataset created", "name": format!("{}/{}", req.pool, req.name) }),
            ),
            Err((status, message)) => json(status, serde_json::json!({ "error": message })),
        };
    };

    if plan.key_format == KeyFormat::Passphrase {
        return create_passphrase_dataset(&state, &client, &req, plan, &full).await;
    }

    // The API runs one replica; this lock still prevents an encrypted create
    // from interleaving with a key check in the same process.
    let _key_guard = DATASET_CREATE_LOCK.lock().await;
    let datasets = match client.list_datasets().await {
        Ok(datasets) => datasets,
        Err(e) => return write_agent_error(&e),
    };
    if datasets.iter().any(|d| d.name == full) {
        return json(
            StatusCode::CONFLICT,
            serde_json::json!({ "error": format!("dataset {full} already exists") }),
        );
    }

    let Some(kube) = state.kube.as_ref() else {
        return json(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({ "error": "dataset encryption needs the Kubernetes client; none is configured" }),
        );
    };
    let namespace = dataset_encryption::keys_namespace();
    let secret_name = match dataset_encryption::secret_name_for_dataset(&full) {
        Ok(name) => name,
        Err(e) => return bad_request(&e),
    };
    match kube.get_json("secret", &secret_name, &namespace).await {
        Ok(None) => {}
        Ok(Some(_)) => {
            return json(
                StatusCode::CONFLICT,
                serde_json::json!({ "error": format!("the dataset key Secret {secret_name} already exists; refusing to overwrite it") }),
            )
        }
        Err(e) => {
            return json(
                StatusCode::BAD_GATEWAY,
                serde_json::json!({ "error": format!("checking the dataset key Secret: {e}") }),
            )
        }
    }

    let key = match RawKey::generate() {
        Ok(key) => key,
        Err(e) => {
            return json(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({ "error": e }),
            )
        }
    };
    let object = match dataset_encryption::key_secret_object(&full, &key, &namespace) {
        Ok(object) => object,
        Err(e) => return bad_request(&e),
    };
    if let Err(e) = kube.apply(&object).await {
        return json(
            StatusCode::BAD_GATEWAY,
            serde_json::json!({ "error": format!("writing the dataset key Secret: {e}") }),
        );
    }

    match client
        .create_dataset_with_key(&req.pool, &req.name, &req.options, key.as_bytes())
        .await
    {
        Ok(()) => {
            tracing::info!(
                "created encrypted dataset {} ({})",
                logsafe::field(&full),
                plan.algorithm.as_zfs_value()
            );
            json(
                StatusCode::CREATED,
                serde_json::json!({
                    "status": "dataset created",
                    "name": full,
                    "encryption": plan.algorithm.as_zfs_value(),
                    "keystatus": "available"
                }),
            )
        }
        Err(e) => {
            // The agent rolls back its own partial dataset. If the dataset is
            // still absent, the key has no owner and can be removed; if it
            // exists (or existence cannot be checked), keep the Secret: deleting
            // the only key copy would make the dataset unrecoverable.
            let exists = match client.list_datasets().await {
                Ok(datasets) => datasets.iter().any(|d| d.name == full),
                Err(_) => true,
            };
            if !exists {
                if let Err(err) = kube.delete("secret", &secret_name, &namespace).await {
                    tracing::warn!(
                        "could not remove the unused dataset key Secret {}: {}",
                        logsafe::field(&secret_name),
                        err
                    );
                }
            } else {
                tracing::error!(
                    "encrypted dataset create reported an error but {} exists; the key Secret was kept",
                    logsafe::field(&full)
                );
            }
            write_agent_error(&e)
        }
    }
}

/// Whether a dataset reports an encrypted state from `zfs list`.
fn is_encrypted_dataset(dataset: &crate::agent::Dataset) -> bool {
    !dataset.encryption.is_empty() && dataset.encryption != "off" && dataset.encryption != "-"
}

fn encryption_root_of(dataset: &crate::agent::Dataset) -> String {
    if dataset.encryption_root.is_empty() {
        dataset.name.clone()
    } else {
        dataset.encryption_root.clone()
    }
}

/// Create a passphrase-keyed encrypted dataset (FR-ENC-05).
///
/// A passphrase dataset keeps no key material anywhere: no Secret is written,
/// and the passphrase is sent once over the authenticated API→agent channel,
/// where the agent feeds it to `zfs create` on stdin. The passphrase is never
/// logged, echoed, put in argv or an `-o` property. A reboot requires the
/// operator to re-enter it (there is no automatic unlock); a lost passphrase is
/// unrecoverable.
async fn create_passphrase_dataset(
    state: &AppState,
    client: &crate::agent::Client,
    req: &CreateDatasetBody,
    plan: crate::dataset_encryption::EncryptionPlan,
    full: &str,
) -> Response {
    let Some(passphrase) = req.passphrase.as_deref().filter(|p| !p.is_empty()) else {
        return bad_request("a passphrase-keyed dataset needs its passphrase");
    };
    if let Err(e) = dataset_encryption::validate_passphrase(passphrase) {
        return bad_request(&e);
    }
    // A passphrase dataset owns no Secret; refuse a stale Secret for this name
    // so a later rotate-to-raw cannot silently adopt an unrelated key.
    if let Some(kube) = state.kube.as_ref() {
        let namespace = dataset_encryption::keys_namespace();
        match dataset_encryption::secret_name_for_dataset(full) {
            Ok(secret_name) => match kube.get_json("secret", &secret_name, &namespace).await {
                Ok(None) => {}
                Ok(Some(_)) => {
                    return json(
                        StatusCode::CONFLICT,
                        serde_json::json!({ "error": format!("the dataset key Secret {secret_name} already exists; refusing to overwrite it") }),
                    )
                }
                Err(e) => {
                    return json(
                        StatusCode::BAD_GATEWAY,
                        serde_json::json!({ "error": format!("checking the dataset key Secret: {e}") }),
                    )
                }
            },
            Err(e) => return bad_request(&e),
        }
    }
    match client
        .create_dataset_with_passphrase(&req.pool, &req.name, &req.options, passphrase)
        .await
    {
        Ok(()) => {
            tracing::info!(
                "created passphrase-encrypted dataset {} ({})",
                logsafe::field(full),
                plan.algorithm.as_zfs_value()
            );
            json(
                StatusCode::CREATED,
                serde_json::json!({
                    "status": "dataset created",
                    "name": full,
                    "encryption": plan.algorithm.as_zfs_value(),
                    "keyformat": "passphrase",
                    "keystatus": "available",
                    "rebootRequiresPassphrase": true,
                    "passphraseRecoverable": false
                }),
            )
        }
        Err(e) => write_agent_error(&e),
    }
}

/// The encryption roots whose keys belong to the destroyed subtree.
///
/// A child that merely inherits encryption reports an ancestor as its
/// `encryptionRoot`; that ancestor survives the destroy and keeps the key its
/// other children need, so only roots inside `<name>/` (or the dataset itself)
/// are eligible for Secret deletion.
fn encryption_roots_in_subtree(
    datasets: &[crate::agent::Dataset],
    name: &str,
) -> (bool, std::collections::BTreeSet<String>) {
    let prefix = format!("{name}/");
    let encrypted_subtree = datasets
        .iter()
        .filter(|d| d.name == name || d.name.starts_with(&prefix))
        .any(is_encrypted_dataset);
    let roots = datasets
        .iter()
        .filter(|d| d.name == name || d.name.starts_with(&prefix))
        .filter(|d| is_encrypted_dataset(d))
        .map(encryption_root_of)
        .filter(|root| root == name || root.starts_with(&prefix))
        .collect();
    (encrypted_subtree, roots)
}

/// Read and validate the key Secret for one encryption root.
#[allow(clippy::result_large_err)]
pub(crate) async fn read_dataset_key(state: &AppState, root: &str) -> Result<RawKey, Response> {
    let kube = state.kube.as_ref().ok_or_else(|| {
        json(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({ "error": "dataset encryption needs the Kubernetes client; none is configured" }),
        )
    })?;
    let namespace = dataset_encryption::keys_namespace();
    let secret_name =
        dataset_encryption::secret_name_for_dataset(root).map_err(|e| bad_request(&e))?;
    match kube.get_json("secret", &secret_name, &namespace).await {
        Ok(Some(secret)) => dataset_encryption::parse_key_secret(&secret, root)
            .map_err(|e| json(StatusCode::CONFLICT, serde_json::json!({ "error": e }))),
        Ok(None) => Err(json(
            StatusCode::CONFLICT,
            serde_json::json!({
                "error": format!("the key Secret for {root} is missing; restore it from your Secret backup before unlocking")
            }),
        )),
        Err(e) => Err(json(
            StatusCode::BAD_GATEWAY,
            serde_json::json!({ "error": format!("reading the dataset key Secret: {e}") }),
        )),
    }
}

/// Read every usable key for a dataset root from its Secret (current, then any
/// staged `keyNext` from an interrupted rotation). Used by unlock so a crashed
/// rotation is recoverable.
#[allow(clippy::result_large_err)]
async fn read_dataset_key_candidates(
    state: &AppState,
    root: &str,
) -> Result<Vec<(dataset_encryption::KeySource, RawKey)>, Response> {
    let kube = state.kube.as_ref().ok_or_else(|| {
        json(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({ "error": "dataset encryption needs the Kubernetes client; none is configured" }),
        )
    })?;
    let namespace = dataset_encryption::keys_namespace();
    let secret_name =
        dataset_encryption::secret_name_for_dataset(root).map_err(|e| bad_request(&e))?;
    match kube.get_json("secret", &secret_name, &namespace).await {
        Ok(Some(secret)) => dataset_encryption::parse_key_secret_candidates(&secret, root)
            .map_err(|e| json(StatusCode::CONFLICT, serde_json::json!({ "error": e }))),
        Ok(None) => Err(json(
            StatusCode::CONFLICT,
            serde_json::json!({
                "error": format!("the key Secret for {root} is missing; restore it from your Secret backup before unlocking")
            }),
        )),
        Err(e) => Err(json(
            StatusCode::BAD_GATEWAY,
            serde_json::json!({ "error": format!("reading the dataset key Secret: {e}") }),
        )),
    }
}

/// Reconcile a raw-key dataset after an interrupted rotation: try the current
/// key, then any staged `keyNext`, and promote whichever the agent accepts so a
/// later reboot unlocks from `data.key`.
#[allow(clippy::result_large_err)]
async fn unlock_root_with_candidates(
    state: &AppState,
    client: &crate::agent::Client,
    root: &str,
) -> Result<(), Response> {
    let candidates = read_dataset_key_candidates(state, root).await?;
    // Whether a staged `keyNext` was present, so we know to clean it up when the
    // current key wins (an interrupted rotation that never applied).
    let had_staged = candidates
        .iter()
        .any(|(source, _)| *source == dataset_encryption::KeySource::Next);
    let mut last_error: Option<Response> = None;
    for (source, key) in candidates {
        match client.unlock_dataset(root, key.as_bytes()).await {
            Ok(()) => {
                if let Some(kube) = state.kube.as_ref() {
                    let namespace = dataset_encryption::keys_namespace();
                    match source {
                        // The staged key was the one ZFS uses: promote it so the
                        // Secret and ZFS agree again.
                        dataset_encryption::KeySource::Next => {
                            if let Ok(object) =
                                dataset_encryption::key_secret_object(root, &key, &namespace)
                            {
                                if let Err(e) = kube.apply(&object).await {
                                    tracing::warn!(
                                        "unlocked {} with its staged key but could not promote the Secret: {}",
                                        logsafe::field(root),
                                        e
                                    );
                                }
                            }
                        }
                        // The current key works and a staged key was left over:
                        // the interrupted rotation never applied, so the staged
                        // key is dead. Rewrite the Secret from the current key to
                        // clear `data.keyNext`; otherwise the retry guard would
                        // block every future rotation permanently.
                        dataset_encryption::KeySource::Current if had_staged => {
                            if let Ok(object) =
                                dataset_encryption::key_secret_object(root, &key, &namespace)
                            {
                                if let Err(e) = kube.apply(&object).await {
                                    tracing::warn!(
                                        "unlocked {} but could not clear its stale staged key: {}",
                                        logsafe::field(root),
                                        e
                                    );
                                }
                            }
                        }
                        dataset_encryption::KeySource::Current => {}
                    }
                }
                return Ok(());
            }
            Err(e) => last_error = Some(write_agent_error(&e)),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        json(
            StatusCode::CONFLICT,
            serde_json::json!({ "error": format!("no usable key for {root}") }),
        )
    }))
}

/// `GET /api/datasets/keystatus?name=<pool>/<dataset>` — authoritative
/// `zfs get` state for one dataset.
pub async fn datasets_keystatus_get(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let name = query
        .get("name")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if let Err(e) = validate_dataset_path(&name) {
        return bad_request(&e);
    }
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client.encryption_status(&name).await {
        Ok(status) => json(StatusCode::OK, serde_json::to_value(status).unwrap()),
        Err(e) => write_agent_error(&e),
    }
}

#[derive(Default, Deserialize)]
struct DatasetUnlockBody {
    #[serde(default)]
    name: String,
    /// One-time passphrase for a passphrase-keyed dataset. Never persisted,
    /// logged or echoed; forwarded once to the agent over the authenticated
    /// channel. Empty for a raw-key dataset (its key comes from its Secret).
    #[serde(default)]
    passphrase: Option<String>,
}

/// `POST /api/datasets/unlock` — explicit administrator unlock after boot.
///
/// There is no automatic unlock. A raw-key dataset's key comes from its Secret;
/// a passphrase-keyed dataset requires the operator to re-enter the passphrase,
/// which is forwarded once and never stored.
pub async fn datasets_unlock_post(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: DatasetUnlockBody = match read_json(body).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    if let Err(e) = validate_dataset_path(&req.name) {
        return bad_request(&e);
    }
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let status = match client.encryption_status(&req.name).await {
        Ok(status) => status,
        Err(e) => return write_agent_error(&e),
    };
    if !status.is_encrypted() {
        return bad_request("dataset is not encrypted");
    }
    let root = if status.encryption_root.is_empty() {
        status.name.clone()
    } else {
        status.encryption_root.clone()
    };
    // Hold the same per-root lock rotation takes, so the passphrase-unlock
    // Secret cleanup cannot delete a key a concurrent `change-key` just
    // promoted (which would leave the dataset unrecoverable after reboot). A
    // concurrent rotation queues behind this unlock. The already-unlocked path
    // takes the same lock and clears the root's quiesce marker, never a child
    // name.
    let _unlock_guard = lock_dataset(&root).await;
    if status.keystatus == "available" {
        // Clear any stale quiesce marker left by an earlier failed unlock so an
        // operator can recover a stuck dataset from this route as well.
        super::files::resume(&state, &root, "unlock").await;
        return json(
            StatusCode::OK,
            serde_json::json!({
                "status": "unlocked", "name": status.name,
                "keystatus": status.keystatus, "alreadyUnlocked": true
            }),
        );
    }
    // Classify by the encryption ROOT, not the requested (possibly child)
    // dataset: `zfs get keyformat` on a child that inherits an ancestor's key
    // reports no key format, so a passphrase root unlocked through a child
    // would otherwise take the raw path and fail. The unlock runs against the
    // root, so the root's status is authoritative.
    let root_status = if root == status.name {
        status.clone()
    } else {
        match client.encryption_status(&root).await {
            Ok(status) => status,
            Err(e) => return write_agent_error(&e),
        }
    };
    if root_status.is_passphrase() {
        let Some(passphrase) = req.passphrase.as_deref().filter(|p| !p.is_empty()) else {
            return bad_request(
                "this dataset is keyed by a passphrase: re-enter it to unlock after a reboot",
            );
        };
        if let Err(e) = dataset_encryption::validate_passphrase(passphrase) {
            return bad_request(&e);
        }
        if let Err(e) = client
            .unlock_dataset_with_passphrase(&root, passphrase)
            .await
        {
            return write_agent_error(&e);
        }
        // A passphrase-keyed root owns no Secret, but an interrupted raw
        // rotation could have left one with a staged `data.keyNext`; the
        // rotation retry guard refuses any Secret with `keyNext`, so the
        // "lock then unlock" remedy must clear it here too.
        if let Some(kube) = state.kube.as_ref() {
            if let Ok(secret_name) = dataset_encryption::secret_name_for_dataset(&root) {
                let namespace = dataset_encryption::keys_namespace();
                match kube.get_json("secret", &secret_name, &namespace).await {
                    Ok(Some(secret))
                        if secret.pointer("/data/keyNext").is_some()
                            || secret.pointer("/data/key").is_some() =>
                    {
                        if let Err(e) = kube.delete("secret", &secret_name, &namespace).await {
                            tracing::error!(
                                "unlocked passphrase dataset {} but could not delete its stale key Secret {}: {}",
                                logsafe::field(&root),
                                logsafe::field(&secret_name),
                                e
                            );
                            return json(
                                StatusCode::BAD_GATEWAY,
                                serde_json::json!({
                                    "status": "unlocked; stale Secret remains",
                                    "name": root,
                                    "staleSecretRemoved": false,
                                    "error": format!("the dataset unlocked but a stale raw-key Secret for {root} could not be deleted; remove it so a later rotation is not blocked"),
                                }),
                            );
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        tracing::warn!(
                            "checking for a stale key Secret for {} after passphrase unlock: {}",
                            logsafe::field(&root),
                            e
                        );
                    }
                }
            }
        }
    } else if let Err(resp) = unlock_root_with_candidates(&state, &client, &root).await {
        return resp;
    }
    let after = match client.encryption_status(&req.name).await {
        Ok(status) => status,
        Err(e) => return write_agent_error(&e),
    };
    tracing::info!(
        "unlocked encrypted dataset {} (keystatus={})",
        logsafe::field(&root),
        after.keystatus
    );
    // Unlocking brings paused shares/apps back (FR-ENC-09). Drop the per-root
    // guard first: the reconcile can talk to the agent for a while and holding
    // the guard would queue `change-key`/destroy behind it.
    drop(_unlock_guard);
    reconcile_encrypted_consumers(state.clone()).await;
    super::files::resume(&state, &root, "unlock").await;
    json(
        StatusCode::OK,
        serde_json::json!({
            "status": "unlocked", "name": after.name, "keystatus": after.keystatus
        }),
    )
}

/// `POST /api/datasets/lock` — unload the key; refused while mounted.
pub async fn datasets_lock_post(State(state): State<Arc<AppState>>, body: Body) -> Response {
    #[derive(Default, Deserialize)]
    struct DatasetNameBody {
        #[serde(default)]
        name: String,
    }
    let req: DatasetNameBody = match read_json(body).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    if let Err(e) = validate_dataset_path(&req.name) {
        return bad_request(&e);
    }
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let status = match client.encryption_status(&req.name).await {
        Ok(status) => status,
        Err(e) => return write_agent_error(&e),
    };
    if !status.is_encrypted() {
        return bad_request("dataset is not encrypted");
    }
    let root = if status.encryption_root.is_empty() {
        status.name.clone()
    } else {
        status.encryption_root.clone()
    };
    if let Err(resp) = super::files::quiesce(&state, &root, "lock").await {
        return resp;
    }
    if let Err(e) = client.lock_dataset(&root).await {
        // Only resume when the dataset is still unlocked/available; an error
        // after `unload-key` actually succeeded (timeout, lost response) must
        // keep the quiesce marker. If the re-check fails, fail closed and keep
        // it quiesced.
        let still_available = match client.encryption_status(&root).await {
            Ok(after) => after.keystatus == "available",
            Err(check_error) => {
                tracing::warn!(
                    "could not re-check the keystatus of {} after a failed lock: {}; leaving it quiesced",
                    logsafe::field(&root),
                    check_error
                );
                false
            }
        };
        if still_available {
            super::files::resume(&state, &root, "lock").await;
        }
        return write_agent_error(&e);
    }
    let after = match client.encryption_status(&req.name).await {
        Ok(status) => status,
        Err(e) => return write_agent_error(&e),
    };
    tracing::info!(
        "locked encrypted dataset {} (keystatus={})",
        logsafe::field(&root),
        after.keystatus
    );
    // A lock must withdraw paused shares/apps promptly (FR-ENC-09).
    reconcile_encrypted_consumers(state.clone()).await;
    json(
        StatusCode::OK,
        serde_json::json!({
            "status": "locked", "name": after.name, "keystatus": after.keystatus
        }),
    )
}

/// `POST /api/datasets/change-key` — rotate an encryption root's key
/// (FR-ENC-10).
///
/// `{name, keyformat}` rotates to a fresh API-minted raw key (a new Secret in
/// `naslos-keys`, and the old Secret's bytes are replaced) or to an
/// operator-supplied passphrase (no Secret; the passphrase travels once and is
/// never persisted). `zfs change-key` rewraps the key without re-encrypting
/// data. The response never echoes the key or passphrase.
pub async fn datasets_change_key_post(State(state): State<Arc<AppState>>, body: Body) -> Response {
    #[derive(Default, Deserialize)]
    struct ChangeKeyBody {
        #[serde(default)]
        name: String,
        #[serde(default)]
        keyformat: String,
        /// Required for `keyformat=passphrase`. Never persisted or echoed.
        #[serde(default)]
        passphrase: Option<String>,
    }
    let req: ChangeKeyBody = match read_json(body).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    if let Err(e) = validate_dataset_path(&req.name) {
        return bad_request(&e);
    }
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let status = match client.encryption_status(&req.name).await {
        Ok(status) => status,
        Err(e) => return write_agent_error(&e),
    };
    if !status.is_encrypted() {
        return bad_request("dataset is not encrypted");
    }
    let root = if status.encryption_root.is_empty() {
        status.name.clone()
    } else {
        status.encryption_root.clone()
    };
    if root != req.name && !status.encryption_root.is_empty() {
        return bad_request(&format!(
            "{0} inherits its key from {1}; rotate the encryption root instead",
            req.name, root
        ));
    }
    // Serialize the status → stage → change-key → promote sequence for this
    // root so two rotations cannot leave the Secret holding a different key
    // than ZFS uses. A concurrent rotation queues behind this one.
    let _rotation_guard = lock_dataset(&root).await;
    // Re-read under the lock: another rotation may have changed the key state.
    let status = match client.encryption_status(&root).await {
        Ok(status) => status,
        Err(e) => return write_agent_error(&e),
    };
    if !status.is_encrypted() {
        return bad_request("dataset is not encrypted");
    }
    let current_root = if status.encryption_root.is_empty() {
        status.name.clone()
    } else {
        status.encryption_root.clone()
    };
    if current_root != root {
        return json(
            StatusCode::CONFLICT,
            serde_json::json!({ "error": format!("the encryption root of {} changed to {current_root}; retry the rotation", req.name) }),
        );
    }
    if status.keystatus != "available" {
        return bad_request(&format!(
            "dataset {} is locked; unlock it before changing its key",
            req.name
        ));
    }

    match req.keyformat.trim() {
        "raw" => {
            // Fail closed: a passphrase supplied for a raw rotation would be
            // silently discarded, contradicting the operator's intent.
            if req.passphrase.as_deref().is_some_and(|p| !p.is_empty()) {
                return bad_request(
                    "a passphrase is only accepted for a keyformat=passphrase rotation",
                );
            }
            rotate_key_to_raw(&state, &client, &root).await
        }
        "passphrase" => {
            let Some(passphrase) = req.passphrase.as_deref().filter(|p| !p.is_empty()) else {
                return bad_request("a passphrase key rotation needs the new passphrase");
            };
            if let Err(e) = dataset_encryption::validate_passphrase(passphrase) {
                return bad_request(&e);
            }
            match client
                .change_dataset_key_passphrase(&root, passphrase)
                .await
            {
                Ok(status) => {
                    // A passphrase key owns no Secret; drop any stale one so a
                    // later rotate-to-raw starts clean. A failed delete must not
                    // hide behind a clean 200: the no-Secret contract is broken
                    // until it is removed, so report it as a partial success the
                    // operator must act on.
                    let mut stale_secret_removed = true;
                    let mut stale_secret_name = String::new();
                    if let Some(kube) = state.kube.as_ref() {
                        if let Ok(secret_name) = dataset_encryption::secret_name_for_dataset(&root)
                        {
                            stale_secret_name = secret_name.clone();
                            if let Err(e) = kube
                                .delete(
                                    "secret",
                                    &secret_name,
                                    &dataset_encryption::keys_namespace(),
                                )
                                .await
                            {
                                stale_secret_removed = false;
                                tracing::error!(
                                    "rotated {} to keyformat=passphrase but could not delete the stale key Secret {}: {}",
                                    logsafe::field(&root),
                                    logsafe::field(&secret_name),
                                    e
                                );
                            }
                        }
                    }
                    if !stale_secret_removed {
                        return json(
                            StatusCode::BAD_GATEWAY,
                            serde_json::json!({
                                "status": "key rotated; stale Secret remains",
                                "name": status.name,
                                "keyformat": status.key_format,
                                "staleSecretRemoved": false,
                                "error": format!("the dataset is now passphrase-keyed but the old raw-key Secret {stale_secret_name} for {root} could not be deleted; remove it manually so a later rotation does not reuse it"),
                            }),
                        );
                    }
                    tracing::info!(
                        "rotated the key of dataset {} to keyformat=passphrase",
                        logsafe::field(&root)
                    );
                    json(
                        StatusCode::OK,
                        serde_json::json!({
                            "status": "key rotated",
                            "name": status.name,
                            "keyformat": status.key_format,
                            "staleSecretRemoved": true,
                            "rebootRequiresPassphrase": true,
                            "passphraseRecoverable": false
                        }),
                    )
                }
                Err(e) => write_agent_error(&e),
            }
        }
        other => bad_request(&format!(
            "keyformat must be raw or passphrase, not {other:?}"
        )),
    }
}

/// Rotate to a fresh API-minted raw key.
///
/// Ordering keeps the key recoverable at every step (FR-ENC-06/10): if a raw
/// key Secret already exists, the new key is first written beside the old one
/// (`data.keyNext`) so a crash after `zfs change-key` still leaves both keys on
/// disk; only after the agent confirms the rotation is the Secret promoted to
/// the new key. A failure before the rotation restores the original Secret. If
/// the dataset was passphrase-keyed (no Secret), the new key is stored first and
/// removed again if the rotation fails.
async fn rotate_key_to_raw(
    state: &Arc<AppState>,
    client: &crate::agent::Client,
    root: &str,
) -> Response {
    let Some(kube) = state.kube.as_ref() else {
        return json(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({ "error": "dataset encryption needs the Kubernetes client; none is configured" }),
        );
    };
    let namespace = dataset_encryption::keys_namespace();
    let secret_name = match dataset_encryption::secret_name_for_dataset(root) {
        Ok(name) => name,
        Err(e) => return bad_request(&e),
    };
    let existing = match kube.get_json("secret", &secret_name, &namespace).await {
        Ok(secret) => secret,
        Err(e) => {
            return json(
                StatusCode::BAD_GATEWAY,
                serde_json::json!({ "error": format!("reading the dataset key Secret: {e}") }),
            )
        }
    };
    // If a prior rotation crashed after `zfs change-key`, the Secret holds an
    // unreconciled `data.keyNext` whose relationship to ZFS's current key is
    // unknown. Do not stage over it: a later unlock reconciles (tries
    // data.key then data.keyNext and promotes the working one). Refuse here so
    // the operator reconciles first rather than orphaning a possibly-current
    // key.
    if let Some(secret) = existing.as_ref() {
        if secret.pointer("/data/keyNext").is_some() {
            return json(
                StatusCode::CONFLICT,
                serde_json::json!({
                    "error": format!("the key Secret for {root} holds an unreconciled staged key (data.keyNext) from an interrupted rotation; run lock then unlock on the dataset, which reconciles it (the working key is promoted and data.keyNext is cleared), then retry the rotation")
                }),
            );
        }
    }
    let previous = match existing.as_ref() {
        Some(secret) => match dataset_encryption::parse_key_secret(secret, root) {
            Ok(key) => Some(key),
            Err(e) => return json(StatusCode::CONFLICT, serde_json::json!({ "error": e })),
        },
        None => None,
    };
    let key = match RawKey::generate() {
        Ok(key) => key,
        Err(e) => {
            return json(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({ "error": e }),
            )
        }
    };

    // Stage the new key durably before ZFS starts depending on it.
    let pending = match dataset_encryption::key_secret_object_with_next(
        root,
        previous.as_ref(),
        &key,
        &namespace,
    ) {
        Ok(object) => object,
        Err(e) => return bad_request(&e),
    };
    if let Err(e) = kube.apply(&pending).await {
        return json(
            StatusCode::BAD_GATEWAY,
            serde_json::json!({ "error": format!("staging the new dataset key Secret: {e}") }),
        );
    }

    match client.change_dataset_key_raw(root, key.as_bytes()).await {
        Ok(status) => {
            let promoted = match dataset_encryption::key_secret_object(root, &key, &namespace) {
                Ok(object) => object,
                Err(e) => return bad_request(&e),
            };
            if let Err(e) = kube.apply(&promoted).await {
                // Both keys are still in the Secret (data.key=old,
                // data.keyNext=new), so the data is recoverable; say so.
                tracing::error!(
                    "rotated the key of {} but could not promote its Secret {}: {}",
                    logsafe::field(root),
                    logsafe::field(&secret_name),
                    e
                );
                return json(
                    StatusCode::BAD_GATEWAY,
                    serde_json::json!({
                        "error": format!("the key was rotated; the Secret {secret_name} still holds the old key as data.key and the new key as data.keyNext: {e}"),
                        "keyformat": "raw",
                        "secretUpdated": false
                    }),
                );
            }
            tracing::info!(
                "rotated the key of dataset {} to keyformat=raw",
                logsafe::field(root)
            );
            json(
                StatusCode::OK,
                serde_json::json!({
                    "status": "key rotated",
                    "name": status.name,
                    "keyformat": status.key_format,
                    "secretUpdated": true
                }),
            )
        }
        Err(e) => {
            // `zfs change-key` may have applied the new key even though this
            // call errored or timed out, so we cannot prove "not applied". The
            // safe action is to KEEP BOTH keys: the staged Secret already holds
            // data.key=old (when one existed) and data.keyNext=new. Deleting or
            // overwriting the new key here could erase the only copy of the key
            // ZFS now uses. Unlock reconciles by trying data.key then
            // data.keyNext and promoting the one that works (see
            // `unlock_root_with_candidates`), and a retried rotation restages.
            tracing::warn!(
                "rotation of {} reported an error; keeping both keys (data.key + data.keyNext) for reconciliation: {}",
                logsafe::field(root),
                e.message
            );
            json(
                StatusCode::BAD_GATEWAY,
                serde_json::json!({
                    "error": format!("the key rotation of {root} reported an error ({}); both keys were kept in the key Secret. The dataset will reconcile on its next unlock, or retry the rotation", e.message),
                    "keyformat": "raw",
                    "secretUpdated": false,
                    "reconciliationRequired": true
                }),
            )
        }
    }
}

/// Options for the shared dataset destroy core.
pub(crate) struct DestroyDatasetOptions<'a> {
    pub recursive: bool,
    /// Bind the destroy to a dataset generation captured earlier. The destroy
    /// is refused (409) unless the dataset currently present has this exact
    /// GUID, so a replacement created under the same name is never destroyed.
    /// `None` preserves the normal handler behaviour (capture the GUID inside
    /// this call and verify it immediately before the agent call).
    pub expected_guid: Option<&'a str>,
    /// Ignore one share record in the consumer guard. Folder deletion uses it
    /// only for its preflight, after checking that this share is its own.
    pub exclude_share: Option<&'a str>,
}

fn agent_error_pair(err: &crate::agent::AgentError) -> (StatusCode, String) {
    if err.status != 0 {
        (
            StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            err.message.clone(),
        )
    } else {
        (StatusCode::BAD_GATEWAY, err.to_string())
    }
}

/// Shared dataset destroy core: zvol refusal, consumer guards, expected-GUID
/// verification, key-Secret cleanup and the GUID-bound agent destroy.
#[allow(clippy::result_large_err)]
pub(crate) async fn destroy_dataset_internal(
    state: &AppState,
    name: &str,
    options: DestroyDatasetOptions<'_>,
) -> Result<serde_json::Value, (StatusCode, String)> {
    if let Err(e) = validate_dataset_path(name) {
        return Err((StatusCode::BAD_REQUEST, e));
    }
    let client = state.agent.clone().ok_or((
        StatusCode::BAD_GATEWAY,
        "agent client not configured".to_string(),
    ))?;

    // Serialize the whole check → GUID verification → destroy → key deletion
    // sequence for this name. The agent locks the name as well.
    let _guard = lock_dataset(name).await;

    // A zvol and a filesystem can share a name; only /api/zvols may destroy a
    // block volume.
    let zvols = client
        .list_zvols()
        .await
        .map_err(|e| agent_error_pair(&e))?;
    if zvols.iter().any(|z| z.name == name) {
        return Err((
            StatusCode::CONFLICT,
            format!("{name} is a zvol; block volumes are only deletable through /api/zvols"),
        ));
    }

    let datasets = client
        .list_datasets()
        .await
        .map_err(|e| agent_error_pair(&e))?;
    let Some(target) = datasets.iter().find(|d| d.name == name).cloned() else {
        return Err((
            StatusCode::NOT_FOUND,
            format!("dataset {name} does not exist"),
        ));
    };
    let expected_guid = match options.expected_guid {
        Some(expected) => {
            if expected.is_empty() || target.guid != expected {
                return Err((
                    StatusCode::CONFLICT,
                    format!(
                        "dataset {name} changed or was recreated; refusing to destroy the replacement"
                    ),
                ));
            }
            Some(expected)
        }
        None => (!target.guid.is_empty()).then_some(target.guid.as_str()),
    };
    if let Err((status, message)) =
        require_destroy_unblocked_excluding_share(state, name, &datasets, options.exclude_share)
    {
        return Err((status, message));
    }

    let (encrypted_subtree, encrypted_roots) = encryption_roots_in_subtree(&datasets, name);
    let root_guids: Vec<(String, String)> = datasets
        .iter()
        .filter(|d| encrypted_roots.contains(&d.name))
        .map(|d| (d.name.clone(), d.guid.clone()))
        .collect();

    // Re-validate the path and re-verify the GUIDs immediately before the
    // destructive agent call: ownership checks above are asynchronous guesses
    // about live state, and the key Secret may only be deleted for the exact
    // dataset generation that was verified here.
    if let Err(e) = validate_dataset_path(name) {
        return Err((StatusCode::BAD_REQUEST, e));
    }
    let current = client
        .list_datasets()
        .await
        .map_err(|e| agent_error_pair(&e))?;
    let Some(current_target) = current.iter().find(|d| d.name == name) else {
        return Err((
            StatusCode::CONFLICT,
            format!("dataset {name} disappeared; retry the request"),
        ));
    };
    if let Some(expected) = expected_guid {
        if current_target.guid != expected {
            return Err((
                StatusCode::CONFLICT,
                format!("dataset {name} changed or was recreated; retry the request"),
            ));
        }
    } else if !target.guid.is_empty() && current_target.guid != target.guid {
        return Err((
            StatusCode::CONFLICT,
            format!("dataset {name} changed or was recreated; retry the request"),
        ));
    }
    for (root, guid) in &root_guids {
        let unchanged = current
            .iter()
            .find(|d| d.name == *root)
            .is_some_and(|d| d.guid == *guid || guid.is_empty());
        if !unchanged {
            return Err((
                StatusCode::CONFLICT,
                format!(
                    "encryption root {root} changed while the destroy was being prepared; retry the request"
                ),
            ));
        }
    }

    super::files::quiesce_pair(state, name, "destroy").await?;
    let destroy_result = client
        .destroy_dataset_with_guid(name, options.recursive, expected_guid)
        .await;
    // Resume on both outcomes: on failure the dataset survived and must be
    // usable again; on success the quiesce entry would otherwise poison a
    // future dataset created with the same name.
    super::files::resume(state, name, "destroy").await;
    destroy_result.map_err(|e| agent_error_pair(&e))?;
    tracing::info!(
        "destroyed dataset {} (recursive={}, encrypted={})",
        logsafe::field(name),
        options.recursive,
        encrypted_subtree
    );
    // `true` only when there was nothing to delete or every delete
    // succeeded; a missing Kubernetes client with roots to delete is not a
    // successful crypto-shred. Only roots whose GUIDs were verified above are
    // removed.
    let mut keys_deleted = encrypted_roots.is_empty();
    if let Some(kube) = state.kube.as_ref() {
        keys_deleted = true;
        let namespace = dataset_encryption::keys_namespace();
        for root in &encrypted_roots {
            let Ok(secret_name) = dataset_encryption::secret_name_for_dataset(root) else {
                keys_deleted = false;
                continue;
            };
            if let Err(e) = kube.delete("secret", &secret_name, &namespace).await {
                keys_deleted = false;
                tracing::warn!(
                    "dataset {} was destroyed but its key Secret {} could not be deleted: {}",
                    logsafe::field(root),
                    logsafe::field(&secret_name),
                    e
                );
            }
        }
    }
    Ok(serde_json::json!({
        "status": "dataset destroyed",
        "name": name,
        "guid": target.guid,
        "keysDeleted": keys_deleted
    }))
}

pub async fn datasets_delete(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let name = query
        .get("name")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let recursive = query.get("recursive").map(|v| v == "true").unwrap_or(false);
    if let Err(e) = validate_dataset_path(&name) {
        return bad_request(&e);
    }
    // Every destroy is irreversible: no dataset type gets a confirmation-free
    // path (R-004).
    if query.get("confirm").map(String::as_str) != Some(name.as_str()) {
        return bad_request(
            "destroying a dataset requires confirm=<dataset name>; the data and its snapshots are irrecoverable",
        );
    }
    match destroy_dataset_internal(
        &state,
        &name,
        DestroyDatasetOptions {
            recursive,
            expected_guid: None,
            exclude_share: None,
        },
    )
    .await
    {
        Ok(value) => json(StatusCode::OK, value),
        Err((status, message)) => json(status, serde_json::json!({ "error": message })),
    }
}

/// Why a live consumer owns this dataset, if any. Runs after a fresh dataset
/// list: the share store and the app dataset registry must both be loaded
/// (fail closed — an unreadable store proves nothing), and VM, share and
/// registered-app ownership are matched by path in both directions.
///
/// Shared with local replication: a forced full receive destroys the
/// destination's contents exactly like a destroy, so it must pass the same
/// ownership guards.
pub(crate) fn dataset_consumer_conflict(
    state: &AppState,
    name: &str,
    datasets: &[crate::agent::Dataset],
) -> Result<(), String> {
    dataset_consumer_conflict_excluding_share(state, name, datasets, None)
}

/// Like [`dataset_consumer_conflict`], but ignores one share record by name.
/// Folder deletion removes its own share first and preflights the destroy
/// guards with that share excluded, so the folder's own share does not block
/// the destroy while every other share still does.
pub(crate) fn dataset_consumer_conflict_excluding_share(
    state: &AppState,
    name: &str,
    datasets: &[crate::agent::Dataset],
    exclude_share: Option<&str>,
) -> Result<(), String> {
    if let Some(owner) = vm_dataset_owner(state, name) {
        return Err(format!(
            "dataset {name} is owned by {owner}; delete the VM through /api/virt/vms instead"
        ));
    }

    if !state.datasets_registry.loaded() {
        return Err(
            "the dataset registry is not loaded; refusing to treat the dataset as unattached without proving no app mounts it".to_string(),
        );
    }

    let mountpoints = subtree_mountpoints(datasets, name);

    for ds in state.datasets_registry.list() {
        if ds.attached_to.is_empty() {
            continue;
        }
        let host = ds.host_path.trim_end_matches('/');
        if mountpoints.iter().any(|mp| paths_overlap(mp, host)) {
            return Err(format!(
                "dataset {name} backs {host}, which is attached to app(s) {}; detach the dataset first",
                ds.attached_to.join(", ")
            ));
        }
    }

    {
        let shares = state.shares.lock().unwrap();
        if !shares.loaded() {
            return Err(
                "the share configuration is not loaded; refusing to destroy a dataset without proving no share serves it".to_string(),
            );
        }
        for share in shares.list() {
            if exclude_share == Some(share.name.as_str()) {
                continue;
            }
            if mountpoints
                .iter()
                .any(|mp| paths_overlap(mp, share.path.trim_end_matches('/')))
            {
                return Err(format!(
                    "dataset {name} overlaps path {}, which share {:?} is serving; delete or repoint the share first",
                    share.path, share.name
                ));
            }
        }
    }

    Ok(())
}

/// A VM dataset path's VM name (`<pool>/vms/<name>`), if any.
fn vm_name_from_dataset(name: &str) -> Option<&str> {
    name.strip_prefix(&format!(
        "{}/vms/",
        name.split('/').next().unwrap_or_default()
    ))
    .and_then(|rest| rest.split('/').next())
    .filter(|vm| !vm.is_empty())
}

/// Rollback only needs to refuse **live writers** (FR-STO-19):
/// - a running VM (unknown supervisor state fails closed) points at the VM
///   snapshot-restore route instead;
/// - a running replication or cloud job always refuses;
/// - an enabled, unlocked share serving the dataset needs the operator's
///   explicit `acknowledgeWriters:true` acknowledgement, so a ransomware
///   recovery is still possible without first reconfiguring shares.
///
/// Disabled/locked shares are not writers. Snapshot destruction does not call
/// this guard: deleting a recovery point cannot corrupt live data.
#[allow(clippy::result_large_err)]
async fn require_rollback_writers(
    state: &AppState,
    client: &crate::agent::Client,
    name: &str,
    acknowledge: bool,
) -> Result<(), Response> {
    if let Some(owner) = vm_dataset_owner(state, name) {
        let vm_name = vm_name_from_dataset(name);
        if let Some(vm_name) = vm_name {
            if let Some(vmd) = state.vmd.as_ref() {
                match vmd.vms_live().await {
                    Ok(live) => {
                        if live
                            .iter()
                            .any(|entry| entry.name == vm_name && entry.state != "stopped")
                        {
                            return Err(json(
                                StatusCode::CONFLICT,
                                serde_json::json!({ "error": format!(
                                    "dataset {name} belongs to a running VM; restore through /api/virt/vms/{vm_name}/snapshots/{{snapshot}}/restore instead"
                                )}),
                            ));
                        }
                    }
                    Err(e) => {
                        return Err(json(
                            StatusCode::CONFLICT,
                            serde_json::json!({ "error": format!(
                                "cannot verify that VM {vm_name:?} is stopped before a rollback: {e}; use /api/virt/vms/{vm_name}/snapshots/{{snapshot}}/restore"
                            )}),
                        ));
                    }
                }
            } else {
                return Err(json(
                    StatusCode::CONFLICT,
                    serde_json::json!({ "error": format!(
                        "dataset {name} belongs to {owner}, but no VM supervisor is configured; use /api/virt/vms/{vm_name}/snapshots/{{snapshot}}/restore"
                    )}),
                ));
            }
        } else {
            return Err(json(
                StatusCode::CONFLICT,
                serde_json::json!({ "error": format!(
                    "dataset {name} is part of {owner}; use /api/virt/vms instead"
                )}),
            ));
        }
    }

    for job in state.replication_jobs.list() {
        if !job.is_running() {
            continue;
        }
        if paths_overlap(job.destination(), name) || paths_overlap(job.source(), name) {
            return Err(json(
                StatusCode::CONFLICT,
                serde_json::json!({ "error": format!(
                    "dataset {name} is being written by replication job {} ({} -> {}); wait for it to finish or cancel the job",
                    job.id(),
                    job.source(),
                    job.destination()
                )}),
            ));
        }
    }
    if let Some(cloud) = state.cloud.as_ref() {
        if let Some(job) = cloud.jobs.running_dataset_overlaps(name) {
            return Err(json(
                StatusCode::CONFLICT,
                serde_json::json!({ "error": format!(
                    "dataset {name} is being used by cloud {} job {} ({}); wait for it to finish or cancel the job",
                    job.kind.as_str(),
                    job.id,
                    job.dataset
                )}),
            ));
        }
    }

    let datasets = match client.list_datasets().await {
        Ok(datasets) => datasets,
        Err(e) => return Err(write_agent_error(&e)),
    };
    let mountpoints = subtree_mountpoints(&datasets, name);

    // A registry dataset attached to an app has a mounted pod that is a live
    // writer (FR-STO-19). Like an enabled share, this is an acknowledgement,
    // not a hard block, so ransomware recovery remains possible.
    let registry = &state.datasets_registry;
    if !registry.loaded() {
        return Err(json(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({ "error": "the dataset registry is not loaded; refusing a rollback without proving no app has the dataset mounted" }),
        ));
    }
    for dataset in registry.list() {
        if dataset.attached_to.is_empty() {
            continue;
        }
        if mountpoints
            .iter()
            .any(|mp| paths_overlap(mp, dataset.host_path.trim_end_matches('/')))
        {
            if acknowledge {
                break;
            }
            return Err(json(
                StatusCode::CONFLICT,
                serde_json::json!({ "error": format!(
                    "dataset {name} is attached to app(s) {}; stop the app or retry with acknowledgeWriters:true to roll back anyway",
                    dataset.attached_to.join(", ")
                )}),
            ));
        }
    }

    let shares = state.shares.lock().unwrap();
    if !shares.loaded() {
        return Err(json(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({ "error": "the share configuration is not loaded; refusing a rollback without proving no enabled share serves the dataset" }),
        ));
    }
    for share in shares.list() {
        if !share.enabled || share.locked {
            continue;
        }
        if mountpoints
            .iter()
            .any(|mp| paths_overlap(mp, share.path.trim_end_matches('/')))
        {
            if acknowledge {
                break;
            }
            return Err(json(
                StatusCode::CONFLICT,
                serde_json::json!({ "error": format!(
                    "dataset {name} is served by enabled share {:?}; stop/disabling the share or retry with acknowledgeWriters:true to roll back anyway",
                    share.name
                )}),
            ));
        }
    }
    Ok(())
}

/// Refuse a destroy while any live consumer owns the dataset. Only a job that
/// is still writing blocks: finished jobs remain in the bounded history for
/// the UI, but a completed replication must not freeze both datasets forever.
#[cfg(test)]
fn require_destroy_unblocked(
    state: &AppState,
    name: &str,
    datasets: &[crate::agent::Dataset],
) -> Result<(), (StatusCode, String)> {
    require_destroy_unblocked_excluding_share(state, name, datasets, None)
}

/// The destroy guards with one share record optionally excluded. Folder
/// deletion preflights with its own share excluded because it removes that
/// share first; every other consumer guard stays exactly the same.
pub(crate) fn require_destroy_unblocked_excluding_share(
    state: &AppState,
    name: &str,
    datasets: &[crate::agent::Dataset],
    exclude_share: Option<&str>,
) -> Result<(), (StatusCode, String)> {
    if let Err(message) =
        dataset_consumer_conflict_excluding_share(state, name, datasets, exclude_share)
    {
        return Err((StatusCode::CONFLICT, message));
    }

    for job in state.replication_jobs.list() {
        if !job.is_running() {
            continue;
        }
        if paths_overlap(job.destination(), name) || paths_overlap(job.source(), name) {
            return Err((
                StatusCode::CONFLICT,
                format!(
                    "dataset {name} is being written by replication job {} ({} -> {}); wait for it to finish or cancel the job",
                    job.id(),
                    job.source(),
                    job.destination()
                ),
            ));
        }
    }

    if let Some(cloud) = state.cloud.as_ref() {
        if let Some(job) = cloud.jobs.running_dataset_overlaps(name) {
            return Err((
                StatusCode::CONFLICT,
                format!(
                    "dataset {name} is being used by cloud {} job {} ({}); wait for it to finish or cancel the job",
                    job.kind.as_str(),
                    job.id,
                    job.dataset
                ),
            ));
        }
    }

    Ok(())
}

// ---- zvols ---------------------------------------------------------------

#[derive(Default, Deserialize)]
struct CreateZvolBody {
    #[serde(default)]
    pool: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    size: String,
    #[serde(default)]
    options: HashMap<String, String>,
}

pub async fn zvols_get(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let pool = query.get("pool").map(|p| p.trim()).unwrap_or_default();
    if !pool.is_empty() && !is_valid_pool_name(pool) {
        return bad_request(&format!("invalid pool name {pool:?}"));
    }
    let result = if pool.is_empty() {
        client.list_zvols().await
    } else {
        client.list_pool_zvols(pool).await
    };
    match result {
        Ok(zvols) => json(StatusCode::OK, serde_json::to_value(zvols).unwrap()),
        Err(e) => write_agent_error(&e),
    }
}

pub async fn zvols_post(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: CreateZvolBody = match read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    if !is_valid_pool_name(&req.pool) {
        return bad_request(&format!("invalid pool name {:?}", req.pool));
    }
    if let Err(e) = validate_dataset_name(&req.name) {
        return bad_request(&e);
    }
    if let Err(e) = validate_zvol_size(&req.size) {
        return bad_request(&e);
    }
    if let Err(e) = validate_zvol_options(&req.options) {
        return bad_request(&e);
    }
    if let Err(resp) = require_pool(&state, &req.pool).await {
        return resp;
    }
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let name = format!("{}/{}", req.pool, req.name);
    let _guard = lock_dataset(&name).await;
    match client.create_zvol(&name, &req.size, &req.options).await {
        Ok(()) => {
            tracing::info!("created zvol {}", logsafe::field(&name));
            json(
                StatusCode::CREATED,
                serde_json::json!({ "status": "zvol created", "name": name }),
            )
        }
        Err(e) => write_agent_error(&e),
    }
}

#[derive(Default, Deserialize)]
struct ResizeZvolBody {
    #[serde(default)]
    size: String,
}

pub async fn zvols_resize(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
    body: Body,
) -> Response {
    let name = query
        .get("name")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if let Err(e) = validate_dataset_path(&name) {
        return bad_request(&e);
    }
    let req: ResizeZvolBody = match read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    if let Err(e) = validate_zvol_size(&req.size) {
        return bad_request(&e);
    }
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let _guard = lock_dataset(&name).await;
    match client.resize_zvol(&name, &req.size).await {
        Ok(()) => {
            tracing::info!(
                "resized zvol {} to {}",
                logsafe::field(&name),
                logsafe::field(req.size.trim())
            );
            json(
                StatusCode::OK,
                serde_json::json!({
                    "status": "zvol resized", "name": name, "size": req.size.trim()
                }),
            )
        }
        Err(e) => write_agent_error(&e),
    }
}

pub async fn zvols_delete(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let name = query
        .get("name")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if let Err(e) = validate_dataset_path(&name) {
        return bad_request(&e);
    }
    if query.get("confirm").map(String::as_str) != Some(name.as_str()) {
        return bad_request("destroying a zvol requires confirm=<zvol name>");
    }
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let _guard = lock_dataset(&name).await;
    match client.delete_zvol(&name, &name).await {
        Ok(()) => {
            tracing::info!("destroyed zvol {}", logsafe::field(&name));
            json(
                StatusCode::OK,
                serde_json::json!({ "status": "zvol destroyed", "name": name }),
            )
        }
        Err(e) => write_agent_error(&e),
    }
}

fn bad_request(msg: &str) -> Response {
    json(StatusCode::BAD_REQUEST, serde_json::json!({ "error": msg }))
}

/// Render a guarded disk-check failure, preserving the agent-derived status
/// (for example 503 degraded or 502 transport) instead of flattening to 400.
#[allow(clippy::result_large_err)]
fn guard_error((status, message): (StatusCode, String)) -> Response {
    json(status, serde_json::json!({ "error": message }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake agent whose dataset listing reports one locked encrypted dataset
    /// and whose config apply fails `fail_first` times before succeeding. The
    /// apply count proves a retry actually re-pushed.
    async fn failing_apply_agent(fail_first: usize) -> (String, Arc<Mutex<usize>>) {
        apply_agent_with_datasets(
            fail_first,
            serde_json::json!([
                {
                    "name": "tank/enc",
                    "mountpoint": "/var/mnt/tank/enc",
                    "encryption": "aes-256-gcm",
                    "keystatus": "unavailable",
                    "encryptionRoot": "tank/enc"
                }
            ]),
        )
        .await
    }

    /// The same fake agent but with a plain (unlocked, unencrypted) dataset, so
    /// a read moves no locked flag.
    async fn plain_apply_agent(fail_first: usize) -> (String, Arc<Mutex<usize>>) {
        apply_agent_with_datasets(
            fail_first,
            serde_json::json!([
                {
                    "name": "tank/plain",
                    "mountpoint": "/var/mnt/tank/plain",
                    "encryption": "off",
                    "keystatus": "none"
                }
            ]),
        )
        .await
    }

    /// A fake agent whose dataset read always fails and whose config apply
    /// succeeds, counting every push.
    async fn unreadable_datasets_agent() -> (String, Arc<Mutex<usize>>) {
        use axum::response::IntoResponse;
        use axum::routing::{get, put};
        use tokio::net::TcpListener;
        let calls = Arc::new(Mutex::new(0usize));
        let counter = calls.clone();
        let app = axum::Router::new()
            .route(
                "/api/v1/datasets",
                get(|| async {
                    (
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        "datasets unavailable",
                    )
                        .into_response()
                }),
            )
            .route(
                "/api/v1/shares/config",
                put(move || {
                    let counter = counter.clone();
                    async move {
                        *counter.lock().unwrap() += 1;
                        axum::Json(serde_json::json!({
                            "applied": true, "revision": "r1",
                            "sambaConfPath": "/var/lib/naslos/smb.conf",
                            "ganeshaConfPath": "/var/lib/naslos/ganesha.conf",
                            "smbShareCount": 0, "nfsExportCount": 0
                        }))
                        .into_response()
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}"), calls)
    }

    /// A fake agent serving `datasets` from `GET /api/v1/datasets` whose config
    /// apply fails `fail_first` times before succeeding.
    async fn apply_agent_with_datasets(
        fail_first: usize,
        datasets: serde_json::Value,
    ) -> (String, Arc<Mutex<usize>>) {
        use axum::response::IntoResponse;
        use axum::routing::{get, put};
        use tokio::net::TcpListener;
        let calls = Arc::new(Mutex::new(0usize));
        let counter = calls.clone();
        let app = axum::Router::new()
            .route(
                "/api/v1/datasets",
                get(move || {
                    let datasets = datasets.clone();
                    async move { axum::Json(datasets) }
                }),
            )
            .route(
                "/api/v1/shares/config",
                put(move || {
                    let counter = counter.clone();
                    async move {
                        let n = {
                            let mut n = counter.lock().unwrap();
                            *n += 1;
                            *n
                        };
                        if n <= fail_first {
                            (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "push failed")
                                .into_response()
                        } else {
                            axum::Json(serde_json::json!({
                                "applied": true, "revision": "r1",
                                "sambaConfPath": "/var/lib/naslos/smb.conf",
                                "ganeshaConfPath": "/var/lib/naslos/ganesha.conf",
                                "smbShareCount": 0, "nfsExportCount": 0
                            }))
                            .into_response()
                        }
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}"), calls)
    }

    #[tokio::test]
    async fn a_failed_shares_push_is_retried_by_the_next_tick() {
        // A locked dataset changes a share's locked flag. The first push fails;
        // without the dirty flag the next tick would see matching flags and
        // never retry, leaving the share exported. The dirty flag keeps it
        // pending until a push succeeds.
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("shares.json");
        std::fs::write(
            &store,
            serde_json::to_vec(&serde_json::json!([
                { "name": "enc", "path": "/var/mnt/tank/enc", "protocol": "smb", "enabled": true }
            ]))
            .unwrap(),
        )
        .unwrap();
        let (base, calls) = failing_apply_agent(1).await;

        let mut state = crate::state::AppState::for_test("test-secret");
        state.shares = Mutex::new(crate::shares::Manager::new(
            store.to_str().unwrap(),
            "/var/mnt",
        ));
        state.samba_users = Mutex::new(crate::shares::SambaUserStore::new(""));
        state.agent = Some(Arc::new(
            crate::agent::Client::new(&base, "token", "").unwrap(),
        ));
        let state = Arc::new(state);

        // The first tick marks the share locked, sets the dirty flag, and its
        // push fails.
        let first = key_state_tick_once(&state).await;
        assert!(first.is_err(), "the first push fails");
        assert_eq!(*calls.lock().unwrap(), 1);
        assert!(state.shares.lock().unwrap().needs_apply());

        // The next tick must retry the push rather than skip it.
        let second = key_state_tick_once(&state).await;
        assert!(second.is_ok(), "{second:?}");
        assert_eq!(
            *calls.lock().unwrap(),
            2,
            "a failed push must be retried by the next tick"
        );
        assert!(!state.shares.lock().unwrap().needs_apply());
    }

    #[tokio::test]
    async fn an_unchanged_fail_closed_config_is_not_re_pushed_every_tick() {
        // With a dataset read that keeps failing, the tick re-renders the same
        // fail-closed config. Once the node acknowledged that exact config, a
        // later tick must skip the unchanged re-push instead of re-applying it
        // every 60 s (FR-ENC-09).
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("shares.json");
        std::fs::write(
            &store,
            serde_json::to_vec(&serde_json::json!([
                { "name": "plain", "path": "/var/mnt/tank/plain", "protocol": "smb", "enabled": true }
            ]))
            .unwrap(),
        )
        .unwrap();
        let (base, calls) = unreadable_datasets_agent().await;

        let mut state = crate::state::AppState::for_test("test-secret");
        state.shares = Mutex::new(crate::shares::Manager::new(
            store.to_str().unwrap(),
            "/var/mnt",
        ));
        state.samba_users = Mutex::new(crate::shares::SambaUserStore::new(""));
        state.agent = Some(Arc::new(
            crate::agent::Client::new(&base, "token", "").unwrap(),
        ));
        let state = Arc::new(state);

        // The first tick cannot read the datasets, withdraws every share (cold
        // start) and pushes the reduced config.
        assert!(key_state_tick_once(&state).await.is_ok());
        assert_eq!(*calls.lock().unwrap(), 1);
        assert!(!state.shares.lock().unwrap().needs_apply());

        // The read still fails, but the rendered config is unchanged and was
        // acknowledged, so the tick must not push it again.
        assert!(key_state_tick_once(&state).await.is_ok());
        assert_eq!(
            *calls.lock().unwrap(),
            1,
            "an unchanged acknowledged fail-closed config must not be re-pushed"
        );
        assert!(key_state_tick_once(&state).await.is_ok());
        assert_eq!(*calls.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn a_startup_push_failure_without_a_lock_change_is_retried_by_the_next_tick() {
        // A startup or explicit apply can fail while every share's locked flag
        // already matches the read (a plain dataset, no lock movement). Relying
        // on a locked-flag change alone would never retry that push; the failed
        // push itself must mark the apply pending so the tick re-pushes.
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("shares.json");
        std::fs::write(
            &store,
            serde_json::to_vec(&serde_json::json!([
                { "name": "plain", "path": "/var/mnt/tank/plain", "protocol": "smb", "enabled": true }
            ]))
            .unwrap(),
        )
        .unwrap();
        let (base, calls) = plain_apply_agent(1).await;

        let mut state = crate::state::AppState::for_test("test-secret");
        state.shares = Mutex::new(crate::shares::Manager::new(
            store.to_str().unwrap(),
            "/var/mnt",
        ));
        state.samba_users = Mutex::new(crate::shares::SambaUserStore::new(""));
        state.agent = Some(Arc::new(
            crate::agent::Client::new(&base, "token", "").unwrap(),
        ));
        let state = Arc::new(state);

        // A startup-style apply reads the datasets, finds no lock-state change,
        // and its push fails.
        let first = crate::server::shares::apply_shares_config(&state).await;
        assert!(first.is_err(), "the startup push fails");
        assert_eq!(*calls.lock().unwrap(), 1);
        assert!(
            state.shares.lock().unwrap().needs_apply(),
            "a failed push must leave the apply pending"
        );

        // The tick must retry the push even though no locked flag moved.
        let second = key_state_tick_once(&state).await;
        assert!(second.is_ok(), "{second:?}");
        assert_eq!(
            *calls.lock().unwrap(),
            2,
            "a failed startup push must be retried by the next tick"
        );
        assert!(!state.shares.lock().unwrap().needs_apply());
    }

    #[test]
    fn concurrent_retry_triggers_start_at_most_one_chain() {
        // The triggers must race on *real* threads, not a current-thread
        // runtime: `try_start_consumer_retry` has no await, so spawned tasks on
        // a single-thread runtime would run one after another and a racy
        // check-then-set would also claim exactly once. A `std::sync::Barrier`
        // over OS threads releases them together, so only the compare-and-swap
        // can keep the claim to one (FR-ENC-09).
        use std::sync::atomic::Ordering;
        use std::sync::{Arc, Barrier};
        let running = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let dirty = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let barrier = Arc::new(Barrier::new(16));
        let mut handles = Vec::new();
        for _ in 0..16 {
            let running = running.clone();
            let dirty = dirty.clone();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                // Line every trigger up so they race the CAS together.
                barrier.wait();
                try_start_consumer_retry(&running, &dirty)
            }));
        }
        let mut claimed = 0usize;
        for handle in handles {
            if handle.join().expect("trigger thread panicked") {
                claimed += 1;
            }
        }
        assert_eq!(claimed, 1, "exactly one concurrent trigger owns the slot");
        assert!(running.load(Ordering::SeqCst));
        assert!(dirty.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_retry_running_while_triggered_coalesces_into_one_more_run() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let running = Arc::new(AtomicBool::new(false));
        let dirty = Arc::new(AtomicBool::new(false));
        let attempts = Arc::new(AtomicUsize::new(0));
        // The first run blocks until the triggers have all arrived, so they land
        // while the chain is in flight.
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());

        assert!(try_start_consumer_retry(&running, &dirty));

        let counter = attempts.clone();
        let entered_run = entered.clone();
        let release_run = release.clone();
        let running_run = running.clone();
        let dirty_run = dirty.clone();
        let coordinator = tokio::spawn(async move {
            run_consumer_retry_single_flight(&running_run, &dirty_run, move || {
                let counter = counter.clone();
                let entered_run = entered_run.clone();
                let release_run = release_run.clone();
                async move {
                    let n = counter.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        entered_run.notify_one();
                        release_run.notified().await;
                    }
                    Ok::<(), String>(())
                }
            })
            .await;
        });

        // Wait for the first run, then fire many triggers while it is in flight.
        entered.notified().await;
        let mut claimed_while_running = 0usize;
        for _ in 0..16 {
            if try_start_consumer_retry(&running, &dirty) {
                claimed_while_running += 1;
            }
        }
        assert_eq!(
            claimed_while_running, 0,
            "a trigger during a running chain must not spawn another"
        );

        release.notify_one();
        coordinator.await.unwrap();
        // The initial run plus exactly one coalesced run; never one per trigger.
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert!(!running.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn dropping_a_claimed_retry_slot_releases_it() {
        // A panic or abort skips the normal release, so the guard's Drop must
        // clear the slot; otherwise later triggers silently no-op forever.
        use std::sync::atomic::{AtomicBool, Ordering};
        let running = AtomicBool::new(false);
        assert!(try_start_consumer_retry(&running, &AtomicBool::new(false)));
        assert!(running.load(Ordering::SeqCst));
        {
            let _guard = ConsumerRetryGuard::new(&running);
            // Unwind path: no explicit release.
        }
        assert!(
            !running.load(Ordering::SeqCst),
            "an unwinding coordinator must release the slot"
        );
        // The slot is claimable again.
        assert!(try_start_consumer_retry(&running, &AtomicBool::new(false)));
    }

    #[tokio::test]
    async fn a_disarmed_guard_does_not_clear_another_owners_claim() {
        // The normal exit releases the slot, then a separate trigger may claim
        // it; the disarmed guard must not clear that new claim on drop.
        use std::sync::atomic::{AtomicBool, Ordering};
        let running = AtomicBool::new(false);
        let dirty = AtomicBool::new(false);
        assert!(try_start_consumer_retry(&running, &dirty));
        {
            let mut guard = ConsumerRetryGuard::new(&running);
            running.store(false, Ordering::SeqCst);
            guard.disarm();
            // Another trigger claims the released slot while the guard lives.
            assert!(try_start_consumer_retry(&running, &dirty));
        }
        assert!(
            running.load(Ordering::SeqCst),
            "a disarmed guard must leave another owner's claim intact"
        );
    }

    #[tokio::test]
    async fn retry_bounded_retries_until_success() {
        let attempts = Arc::new(Mutex::new(0u32));
        let seen = attempts.clone();
        let result = retry_bounded(3, std::time::Duration::from_millis(1), || {
            let seen = seen.clone();
            async move {
                let mut n = seen.lock().unwrap();
                *n += 1;
                if *n < 3 {
                    Err(format!("fail {n}"))
                } else {
                    Ok(())
                }
            }
        })
        .await;
        assert!(result.is_ok());
        assert_eq!(*attempts.lock().unwrap(), 3, "it must retry until success");
    }

    #[tokio::test]
    async fn retry_bounded_gives_up_and_returns_the_last_error() {
        let attempts = Arc::new(Mutex::new(0u32));
        let seen = attempts.clone();
        let result = retry_bounded(2, std::time::Duration::from_millis(1), || {
            let seen = seen.clone();
            async move {
                let mut n = seen.lock().unwrap();
                *n += 1;
                Err(format!("fail {n}"))
            }
        })
        .await;
        assert_eq!(result.unwrap_err(), "fail 2");
        assert_eq!(*attempts.lock().unwrap(), 2, "it must stop at the bound");
    }

    #[tokio::test]
    async fn bounded_inline_attempt_returns_applied_on_success() {
        let outcome =
            bounded_inline_attempt(std::time::Duration::from_millis(50), || async { Ok(()) }).await;
        assert!(matches!(outcome, InlineReconcile::Applied));
    }

    #[tokio::test]
    async fn bounded_inline_attempt_hands_off_on_failure() {
        let outcome = bounded_inline_attempt(std::time::Duration::from_millis(50), || async {
            Err("agent down".to_string())
        })
        .await;
        match outcome {
            InlineReconcile::NeedsRetry(reason) => assert!(reason.contains("agent down")),
            InlineReconcile::Applied => panic!("a failure must ask for a retry"),
        }
    }

    #[tokio::test]
    async fn bounded_inline_attempt_hands_off_when_it_times_out() {
        let outcome = bounded_inline_attempt(std::time::Duration::from_millis(20), || async {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            Ok(())
        })
        .await;
        match outcome {
            InlineReconcile::NeedsRetry(reason) => {
                assert!(reason.contains("did not finish"), "{reason}")
            }
            InlineReconcile::Applied => panic!("a timeout must ask for a retry"),
        }
    }

    #[tokio::test]
    async fn a_running_cloud_send_blocks_destroying_its_source() {
        let state = AppState::for_test("test-secret");
        state
            .cloud
            .as_ref()
            .unwrap()
            .jobs
            .remember_running_for_test(
                "cloud-1",
                crate::cloud::jobs::JobKind::Send,
                "dest",
                "tank/src",
                "tank/src",
            );
        let error = require_destroy_unblocked(&state, "tank/src", &[]).unwrap_err();
        assert_eq!(error.0, StatusCode::CONFLICT);
        assert!(error.1.contains("cloud send"), "{}", error.1);
        assert!(error.1.contains("cloud-1"), "{}", error.1);
    }

    #[test]
    fn pool_and_dataset_validators() {
        assert!(is_valid_pool_name("tank"));
        assert!(!is_valid_pool_name("-f"));
        assert!(validate_dataset_name("media/2026").is_ok());
        assert!(validate_dataset_name("../x").is_err());
        assert!(validate_dataset_path("tank/media").is_ok());
        assert!(validate_dataset_path("media").is_err());
        // Existing ZFS/TrueNAS system datasets are dot-prefixed; manage them
        // (delete/snapshot/backup) even though new ones cannot be created.
        assert!(validate_dataset_path("Data/.system").is_ok());
        assert!(validate_dataset_path("Data/.system/configs-ae32c386").is_ok());
        assert!(validate_dataset_name(".system").is_err());
        assert!(validate_dataset_path("Data/../etc").is_err());
        assert!(validate_dataset_path("Data/..").is_err());
        assert_eq!(whole_disk_path("/dev/sdc2").as_deref(), Some("/dev/sdc"));
        assert_eq!(
            whole_disk_path("/dev/nvme0n1p1").as_deref(),
            Some("/dev/nvme0n1")
        );
        assert_eq!(whole_disk_path("/dev/sdc"), None);
        assert_eq!(whole_disk_path("/dev/zd32"), None);
    }

    #[test]
    fn member_paths_are_absolute_and_traversal_free() {
        assert_eq!(normalize_member_path("sdc").as_deref(), Some("/dev/sdc"));
        assert_eq!(
            normalize_member_path("/dev/sdc").as_deref(),
            Some("/dev/sdc")
        );
        assert_eq!(
            normalize_member_path("/dev/disk/by-id/ata-WDC_XYZ").as_deref(),
            Some("/dev/disk/by-id/ata-WDC_XYZ")
        );
        // A file-backed drill vdev under the datasets root is a valid member.
        assert_eq!(
            normalize_member_path("/var/mnt/drill/d1.img").as_deref(),
            Some("/var/mnt/drill/d1.img")
        );
        for bad in [
            "",
            "..",
            "../etc/passwd",
            "/dev/../etc/passwd",
            "/dev/",
            "/dev//sdc",
            "sdc/../sda",
            "/etc/passwd",
            "/var/mnt/../etc/passwd",
            "/var/mnt/",
            "/var/tmp/drill.img",
        ] {
            assert_eq!(normalize_member_path(bad), None, "{bad}");
        }

        // A disk being written must be an absolute /dev path: a bare node is
        // not accepted for replace/attach.
        assert_eq!(normalize_dev_path("/dev/sdc").as_deref(), Some("/dev/sdc"));
        for bad in ["sdc", "/dev/../etc/passwd", "/etc/passwd", ""] {
            assert_eq!(normalize_dev_path(bad), None, "{bad}");
        }
    }

    #[test]
    fn spare_replace_path_forwards_a_canonical_dev_path() {
        // `zpool status` printed the spare as a bare node (a pool created from
        // bare nodes). The caller's `/dev/sdf` and the printed `sdf` both reach
        // the agent as `/dev/sdf`, never a bare name.
        assert_eq!(
            spare_replace_path("/dev/sdf", "sdf").as_deref(),
            Some("/dev/sdf")
        );
        assert_eq!(
            spare_replace_path("sdf", "sdf").as_deref(),
            Some("/dev/sdf")
        );
        // A by-id spare printed exactly as stored is forwarded unchanged.
        assert_eq!(
            spare_replace_path("/dev/disk/by-id/ata-WDC_XYZ", "/dev/disk/by-id/ata-WDC_XYZ")
                .as_deref(),
            Some("/dev/disk/by-id/ata-WDC_XYZ")
        );
        // A bare printed name is normalized even when the caller only gave the
        // final component.
        assert_eq!(
            spare_replace_path("ata-WDC_XYZ", "/dev/disk/by-id/ata-WDC_XYZ").as_deref(),
            Some("/dev/disk/by-id/ata-WDC_XYZ")
        );
        // A caller path that does not normalize is never forwarded; the printed
        // name is the fallback.
        assert_eq!(
            spare_replace_path("/dev/../etc/passwd", "sdf").as_deref(),
            Some("/dev/sdf")
        );
        // Neither side is a `/dev` path (a file-backed drill vdev) is refused.
        assert_eq!(
            spare_replace_path("/var/mnt/drill/d1.img", "/var/mnt/drill/d1.img"),
            None
        );
        assert_eq!(spare_replace_path("../sda", "/dev/../sda"), None);
    }

    #[test]
    fn zvol_sizes_are_not_rounded_into_validity() {
        assert_eq!(validate_zvol_size("10G").unwrap(), 10 * 1024 * 1024 * 1024);
        assert_eq!(validate_zvol_size("512").unwrap(), 512);
        for bad in ["0.1", "1.5", "0", "-1G", "lots"] {
            assert!(validate_zvol_size(bad).is_err(), "{bad}");
        }
        for ok in ["512", "4K", "16M"] {
            assert!(validate_volblocksize(ok).is_ok(), "{ok}");
        }
        // 1023.5 rounds to 1024 but is not a power-of-two size the user typed.
        for bad in ["1023.5", "1023", "3M"] {
            assert!(validate_volblocksize(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn snapshot_names_cannot_become_flags_or_paths() {
        assert!(validate_snapshot_name("naslos-rep-abcd-20260101T000000Z").is_ok());
        assert!(validate_snapshot_name("manual.2026-01-01_10:00+00").is_ok());
        assert!(validate_snapshot_name("-F").is_err());
        assert!(validate_snapshot_name("snap@other").is_err());
        assert!(validate_snapshot_name("snap name").is_err());
        assert!(validate_snapshot_name("snap/child").is_err());
        assert!(validate_snapshot_name("").is_err());
        assert!(validate_snapshot_name(" snap").is_err());
    }

    #[test]
    fn disk_selection_rules() {
        let usable: std::collections::HashSet<String> =
            ["/dev/sdb".to_string()].into_iter().collect();
        let mut in_pool = HashMap::new();
        in_pool.insert("/dev/sdc".to_string(), "other".to_string());

        let no_sigs = HashMap::new();
        let none: Vec<String> = Vec::new();

        assert!(
            validate_disk_selection(&["/dev/sdb".into()], &usable, &in_pool, &no_sigs, &none)
                .is_ok()
        );
        assert!(
            validate_disk_selection(&["sdb".into()], &usable, &in_pool, &no_sigs, &none).is_err()
        );
        assert!(validate_disk_selection(
            &["/dev/sdb".into(), "/dev/sdb".into()],
            &usable,
            &in_pool,
            &no_sigs,
            &none
        )
        .is_err());
        assert!(
            validate_disk_selection(&["/dev/sdc".into()], &usable, &in_pool, &no_sigs, &none)
                .is_err()
        );
        assert!(
            validate_disk_selection(&["/dev/sdz".into()], &usable, &in_pool, &no_sigs, &none)
                .is_err()
        );

        // A formatted disk needs an explicit per-disk confirmation.
        let mut sigs = HashMap::new();
        sigs.insert("/dev/sdb".to_string(), vec!["ext4".to_string()]);
        assert!(
            validate_disk_selection(&["/dev/sdb".into()], &usable, &in_pool, &sigs, &none).is_err()
        );
        assert!(validate_disk_selection(
            &["/dev/sdb".into()],
            &usable,
            &in_pool,
            &sigs,
            &["/dev/sdb".to_string()]
        )
        .is_ok());

        // A ZFS label is never overridable, whether Talos reports it as
        // `zfs` (discoveredvolumes) or another tool as `zfs_member`.
        for sig in ["zfs", "zfs_member"] {
            let mut zfs = HashMap::new();
            zfs.insert("/dev/sdb".to_string(), vec![sig.to_string()]);
            assert!(validate_disk_selection(
                &["/dev/sdb".into()],
                &usable,
                &in_pool,
                &zfs,
                &["/dev/sdb".to_string()]
            )
            .is_err());
        }
    }
    #[test]
    fn destroyed_pool_label_allowance_is_exact_and_still_needs_wipe_consent() {
        let usable: std::collections::HashSet<String> =
            ["/dev/sdb".to_string(), "/dev/sdd".to_string()]
                .into_iter()
                .collect();
        let in_pool = HashMap::new();
        let mut sigs = HashMap::new();
        sigs.insert("/dev/sdb".to_string(), vec!["zfs_member".to_string()]);
        let none: Vec<String> = Vec::new();
        // Not allowed: ordinary guard refuses.
        assert!(validate_disk_selection_with(
            &["/dev/sdb".into()],
            &usable,
            &in_pool,
            &sigs,
            &["/dev/sdb".into()],
            &none
        )
        .is_err());
        // Allowed list naming another device does not cover /dev/sdb.
        assert!(validate_disk_selection_with(
            &["/dev/sdb".into()],
            &usable,
            &in_pool,
            &sigs,
            &["/dev/sdb".into()],
            &["/dev/sdd".into()]
        )
        .is_err());
        // Allowed for this exact destroyed-pool device, but wipe consent is
        // still required.
        assert!(validate_disk_selection_with(
            &["/dev/sdb".into()],
            &usable,
            &in_pool,
            &sigs,
            &none,
            &["/dev/sdb".into()]
        )
        .is_err());
        assert!(validate_disk_selection_with(
            &["/dev/sdb".into()],
            &usable,
            &in_pool,
            &sigs,
            &["/dev/sdb".into()],
            &["/dev/sdb".into()]
        )
        .is_ok());
    }

    #[test]
    fn whole_disk_paths_match_shared_fixture() {
        for line in include_str!("../../../testdata/zfs_device_paths.txt").lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (input, expected) = line
                .split_once('|')
                .expect("fixture line is input|expected");
            let want = match expected.trim() {
                "" => None,
                value => Some(value.to_string()),
            };
            assert_eq!(whole_disk_path(input.trim()), want, "for {input}");
        }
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
    fn import_requires_an_explicit_pool_name() {
        assert!(import_pool_name(ImportBody {
            name: String::new(),
            ..Default::default()
        })
        .is_err());
        assert!(import_pool_name(ImportBody {
            name: "  ".into(),
            ..Default::default()
        })
        .is_err());
        assert!(import_pool_name(ImportBody {
            name: "../tank".into(),
            ..Default::default()
        })
        .is_err());
        assert_eq!(
            import_pool_name(ImportBody {
                name: "tank".into(),
                ..Default::default()
            })
            .unwrap(),
            "tank"
        );
    }

    #[test]
    fn encryption_options_accept_raw_keys_and_passphrases() {
        let mut valid = HashMap::new();
        valid.insert("encryption".to_string(), "aes-256-gcm".to_string());
        valid.insert("keyformat".to_string(), "raw".to_string());
        validate_dataset_create_options(&valid).expect("raw keys are implemented");

        let mut passphrase = HashMap::new();
        passphrase.insert("encryption".to_string(), "on".to_string());
        passphrase.insert("keyformat".to_string(), "passphrase".to_string());
        validate_dataset_create_options(&passphrase)
            .expect("passphrase-keyed datasets are implemented (FR-ENC-05)");

        let mut malformed = HashMap::new();
        malformed.insert("encryption".to_string(), "rot13".to_string());
        malformed.insert("keyformat".to_string(), "raw".to_string());
        let err = validate_dataset_create_options(&malformed).unwrap_err();
        assert!(err.contains("unsupported encryption"), "{err}");

        let mut caller_location = HashMap::new();
        caller_location.insert("encryption".to_string(), "aes-256-gcm".to_string());
        caller_location.insert("keyformat".to_string(), "raw".to_string());
        caller_location.insert("keylocation".to_string(), "file:///tmp/key".to_string());
        let err = validate_dataset_create_options(&caller_location).unwrap_err();
        assert!(err.contains("keylocation"), "{err}");
    }

    #[test]
    fn key_material_is_never_a_dataset_option() {
        for key in ["key", "passphrase", "encryption_key"] {
            let options = HashMap::from([(key.to_string(), "secret".to_string())]);
            let err = validate_dataset_create_options(&options).unwrap_err();
            assert!(err.contains("unsupported dataset option"), "{key}: {err}");
            assert!(!err.contains("secret"), "the error echoed the value: {err}");
        }
    }

    fn encrypted_dataset(name: &str, root: &str) -> crate::agent::Dataset {
        crate::agent::Dataset {
            name: name.to_string(),
            encryption: "aes-256-gcm".to_string(),
            keystatus: "available".to_string(),
            encryption_root: root.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn inherited_child_destroy_keeps_the_ancestor_key() {
        let datasets = vec![
            encrypted_dataset("tank/secure", "tank/secure"),
            encrypted_dataset("tank/secure/docs", "tank/secure"),
            encrypted_dataset("tank/secure/docs/child", "tank/secure"),
        ];

        let (encrypted, roots) = encryption_roots_in_subtree(&datasets, "tank/secure/docs");
        assert!(encrypted, "the subtree is encrypted");
        assert!(
            roots.is_empty(),
            "the surviving ancestor key must not be deleted: {roots:?}"
        );
    }

    #[test]
    fn root_destroy_selects_only_roots_inside_the_subtree() {
        let datasets = vec![
            encrypted_dataset("tank/secure", "tank/secure"),
            encrypted_dataset("tank/secure/docs", "tank/secure"),
            encrypted_dataset("tank/secure/docs/own", "tank/secure/docs/own"),
        ];

        let (encrypted, roots) = encryption_roots_in_subtree(&datasets, "tank/secure");
        assert!(encrypted);
        assert_eq!(
            roots,
            std::collections::BTreeSet::from([
                "tank/secure".to_string(),
                "tank/secure/docs/own".to_string(),
            ])
        );
    }
    fn plain_dataset(name: &str, mountpoint: &str, guid: &str) -> crate::agent::Dataset {
        crate::agent::Dataset {
            name: name.to_string(),
            mountpoint: mountpoint.to_string(),
            guid: guid.to_string(),
            encryption: "off".to_string(),
            ..Default::default()
        }
    }

    fn vm_spec(name: &str, pool: &str) -> naslos_vmd::model::VmSpec {
        naslos_vmd::model::VmSpec {
            name: name.into(),
            pool: pool.into(),
            cpu: 1,
            mem_mib: 256,
            autostart: false,
            firmware: naslos_vmd::model::Firmware::default(),
            secure_boot: false,
            tpm: false,
            desired: naslos_vmd::model::DesiredState::default(),
            disk: naslos_vmd::model::DiskSpec {
                size_gb: 2,
                ..Default::default()
            },
            net: naslos_vmd::model::NetSpec::default(),
            cloud_init: None,
            iso: None,
        }
    }

    #[test]
    fn overlap_uses_component_boundaries_in_both_directions() {
        assert!(paths_overlap("/var/mnt/tank/media", "/var/mnt/tank/media"));
        assert!(paths_overlap("/var/mnt/tank", "/var/mnt/tank/media"));
        assert!(paths_overlap("/var/mnt/tank/media", "/var/mnt/tank"));
        assert!(paths_overlap(
            "/var/mnt/tank/media",
            "/var/mnt/tank/media/sub"
        ));
        assert!(!paths_overlap("/var/mnt/tank2", "/var/mnt/tank"));
        assert!(!paths_overlap("/var/mnt/other", "/var/mnt/tank/media"));
    }

    #[test]
    fn destroy_guard_rejects_a_vm_dataset() {
        let state = AppState::for_test("s");
        state.vms.create(vm_spec("alpha", "tank")).expect("vm");
        let datasets = vec![plain_dataset(
            "tank/vms/alpha",
            "/var/mnt/tank/vms/alpha",
            "1",
        )];
        let err = require_destroy_unblocked(&state, "tank/vms/alpha", &datasets)
            .expect_err("vm dataset must be refused");
        assert_eq!(err.0, StatusCode::CONFLICT);
        assert!(err.1.contains("VM"), "{}", err.1);
    }

    #[test]
    fn destroy_guard_rejects_an_attached_app_dataset() {
        let state = AppState::for_test("s");
        state
            .datasets_registry
            .add(crate::datasets::ManagedDataset {
                name: "media".into(),
                host_path: "/var/mnt/tank/media".into(),
                shared: false,
                warning_acknowledged: false,
                created_at: None,
                attached_to: Vec::new(),
            })
            .expect("register");
        state
            .datasets_registry
            .attach("media", "sonarr")
            .expect("attach");
        let datasets = vec![plain_dataset("tank", "/var/mnt/tank", "1")];
        let err = require_destroy_unblocked(&state, "tank", &datasets)
            .expect_err("an attached app dataset blocks its parent");
        assert_eq!(err.0, StatusCode::CONFLICT);
        assert!(err.1.contains("sonarr"), "{}", err.1);
    }

    #[test]
    fn destroy_guard_rejects_a_share_inside_or_above_the_dataset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shares.json");
        std::fs::write(
            &path,
            r#"[{"name":"media","path":"/var/mnt/tank/media/sub","protocol":"smb","enabled":true}]"#,
        )
        .unwrap();
        let state = AppState::for_test("s");
        *state.shares.lock().unwrap() =
            crate::shares::Manager::new(&path.display().to_string(), "/var/mnt");
        assert!(state.shares.lock().unwrap().loaded());

        let datasets = vec![
            plain_dataset("tank", "/var/mnt/tank", "1"),
            plain_dataset("tank/media", "/var/mnt/tank/media", "2"),
        ];
        // A child share blocks the parent dataset.
        let err = require_destroy_unblocked(&state, "tank", &datasets)
            .expect_err("ancestor share must block");
        assert_eq!(err.0, StatusCode::CONFLICT);
        assert!(err.1.contains("media"), "{}", err.1);
        // And a share path inside the dataset blocks it directly.
        let err = require_destroy_unblocked(&state, "tank/media", &datasets)
            .expect_err("share path inside the dataset must block");
        assert_eq!(err.0, StatusCode::CONFLICT);
    }

    #[test]
    fn destroy_guard_fails_closed_when_shares_are_not_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shares.json");
        std::fs::write(&path, "{not json").unwrap();
        let state = AppState::for_test("s");
        *state.shares.lock().unwrap() =
            crate::shares::Manager::new(&path.display().to_string(), "/var/mnt");
        assert!(!state.shares.lock().unwrap().loaded());
        let datasets = vec![plain_dataset("tank/media", "/var/mnt/tank/media", "1")];
        let err = require_destroy_unblocked(&state, "tank/media", &datasets)
            .expect_err("an unloaded share store must fail closed");
        assert_eq!(err.0, StatusCode::CONFLICT);
        assert!(err.1.contains("not loaded"), "{}", err.1);
    }

    #[test]
    fn destroy_guard_rejects_a_running_replication_source_or_destination() {
        let state = AppState::for_test("s");
        state
            .replication_jobs
            .remember_running_for_test("tank/src", "tank/replica");
        let datasets = vec![plain_dataset("tank/replica", "/var/mnt/tank/replica", "1")];
        let err = require_destroy_unblocked(&state, "tank/replica", &datasets)
            .expect_err("replication destination");
        assert_eq!(err.0, StatusCode::CONFLICT);
        assert!(err.1.contains("replication job"), "{}", err.1);
        let err = require_destroy_unblocked(&state, "tank/src", &datasets)
            .expect_err("replication source");
        assert_eq!(err.0, StatusCode::CONFLICT);
    }

    #[test]
    fn destroy_guard_ignores_a_finished_replication_job() {
        let state = AppState::for_test("s");
        state
            .replication_jobs
            .remember_for_test("tank/src", "tank/replica");
        let datasets = vec![plain_dataset("tank/replica", "/var/mnt/tank/replica", "1")];
        require_destroy_unblocked(&state, "tank/replica", &datasets)
            .expect("a finished job must not block its destination");
        require_destroy_unblocked(&state, "tank/src", &datasets)
            .expect("a finished job must not block its source");
    }

    #[test]
    fn destroy_guard_fails_closed_when_the_dataset_registry_is_not_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("datasets.json");
        std::fs::write(&path, "{not json").unwrap();
        let registry = crate::datasets::Registry::new(&path.display().to_string(), "");
        assert!(!registry.loaded());
        let mut state = AppState::for_test("s");
        state.datasets_registry = std::sync::Arc::new(registry);
        let datasets = vec![plain_dataset("tank/media", "/var/mnt/tank/media", "1")];
        let err = require_destroy_unblocked(&state, "tank/media", &datasets)
            .expect_err("an unloaded registry must fail closed");
        assert_eq!(err.0, StatusCode::CONFLICT);
        assert!(err.1.contains("dataset registry"), "{}", err.1);
    }

    #[test]
    fn pool_create_refuses_create_only_encryption_options() {
        for key in ["encryption", "keyformat", "keylocation"] {
            let options = HashMap::from([(key.to_string(), "aes-256-gcm".to_string())]);
            let err = validate_pool_create_options(&options).unwrap_err();
            assert!(err.contains("create-only encryption"), "{key}: {err}");
        }
        assert!(validate_pool_create_options(&HashMap::from([(
            "compression".to_string(),
            "zstd".to_string()
        )]))
        .is_ok());
    }

    #[tokio::test]
    async fn api_dataset_locks_serialize_the_same_name_only() {
        let guard = lock_dataset("tank/lock-test").await;
        let waiter = tokio::spawn(async {
            let _guard = lock_dataset("tank/lock-test").await;
            true
        });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(!waiter.is_finished(), "the same name must wait");
        drop(guard);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
                .await
                .expect("released")
                .expect("task")
        );

        let guard = lock_dataset("tank/lock-test").await;
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(200),
                lock_dataset("tank/lock-other")
            )
            .await
            .is_ok(),
            "different names must not block each other"
        );
        drop(guard);
    }

    #[test]
    fn dataset_update_rejects_unknown_and_invalid_properties() {
        let mut ok = HashMap::new();
        ok.insert("compression".to_string(), "zstd".to_string());
        ok.insert("atime".to_string(), "on".to_string());
        ok.insert("quota".to_string(), "none".to_string());
        ok.insert("refquota".to_string(), "500G".to_string());
        ok.insert("reservation".to_string(), "10G".to_string());
        ok.insert("recordsize".to_string(), "1M".to_string());
        ok.insert("special_small_blocks".to_string(), "32K".to_string());
        ok.insert("snapdir".to_string(), "hidden".to_string());
        validate_dataset_update_options(&ok).expect("the allow-list is accepted");

        for (key, value) in [
            ("mountpoint", "/"),
            ("encryption", "aes-256-gcm"),
            ("recordsize", "huge"),
            ("atime", "yes"),
            ("snapdir", "sometimes"),
            ("refquota", "lots"),
        ] {
            let bad = HashMap::from([(key.to_string(), value.to_string())]);
            assert!(
                validate_dataset_update_options(&bad).is_err(),
                "{key}={value} must be refused"
            );
        }
        assert!(validate_dataset_update_options(&HashMap::new()).is_err());
    }

    #[test]
    fn clone_target_must_be_a_new_name_in_the_same_pool() {
        validate_clone_target("tank/data", "tank/data-clone").expect("same pool target");
        validate_clone_target("tank/data", "tank/nested/data-clone").expect("nested target");
        for target in [
            "other/data-clone",
            "/tank/escape",
            "tank/../escape",
            "tank/.system",
            "tank/data@snap",
            "tank/",
        ] {
            assert!(
                validate_clone_target("tank/data", target).is_err(),
                "{target} must be refused"
            );
        }
    }

    #[test]
    fn hold_tags_cannot_look_like_options() {
        for ok in ["keep", "naslos-hold_1", "a.b:c+d"] {
            validate_hold_tag(ok).unwrap_or_else(|e| panic!("{ok}: {e}"));
        }
        for bad in ["", "-force", "has space", "line\nbreak"] {
            assert!(validate_hold_tag(bad).is_err(), "{bad:?} must be refused");
        }
    }

    /// A fake agent for dataset lifecycle tests: one pool, the supplied
    /// dataset listing, snapshot details, and successful mutation routes. Every
    /// request is recorded so a test can prove the handler completed.
    async fn lifecycle_agent(
        datasets: serde_json::Value,
        details: serde_json::Value,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        use axum::response::IntoResponse;
        use axum::routing::{get, post, put};
        use tokio::net::TcpListener;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let app = axum::Router::new()
            .route(
                "/api/v1/pools",
                get(|| async {
                    axum::Json(serde_json::json!([{
                        "name": "tank",
                        "size": "1T",
                        "alloc": "0",
                        "free": "1T",
                        "health": "ONLINE"
                    }]))
                }),
            )
            .route(
                "/api/v1/datasets",
                get(move || {
                    let datasets = datasets.clone();
                    async move { axum::Json(datasets) }
                }),
            )
            .route(
                "/api/v1/datasets/{*rest}",
                put(|| async {
                    (
                        StatusCode::OK,
                        axum::Json(serde_json::json!({ "status": "ok" })),
                    )
                        .into_response()
                }),
            )
            .route(
                "/api/v1/snapshot-details/{*rest}",
                get(move || {
                    let details = details.clone();
                    async move { axum::Json(details) }
                }),
            )
            .route(
                "/api/v1/snapshots/{*rest}",
                post({
                    let calls = calls.clone();
                    move |request: axum::extract::Request| {
                        calls
                            .lock()
                            .unwrap()
                            .push(format!("POST {}", request.uri().path()));
                        async {
                            (
                                StatusCode::OK,
                                axum::Json(serde_json::json!({ "status": "ok" })),
                            )
                                .into_response()
                        }
                    }
                })
                .delete({
                    let calls = calls.clone();
                    move |request: axum::extract::Request| {
                        calls
                            .lock()
                            .unwrap()
                            .push(format!("DELETE {}", request.uri().path()));
                        async {
                            (
                                StatusCode::OK,
                                axum::Json(serde_json::json!({ "status": "ok" })),
                            )
                                .into_response()
                        }
                    }
                }),
            )
            .route(
                "/api/v1/rollback/{*rest}",
                post({
                    let calls = calls.clone();
                    move |request: axum::extract::Request| {
                        calls
                            .lock()
                            .unwrap()
                            .push(format!("POST {}", request.uri().path()));
                        async {
                            (
                                StatusCode::OK,
                                axum::Json(serde_json::json!({ "status": "ok" })),
                            )
                                .into_response()
                        }
                    }
                }),
            )
            .route(
                "/api/v1/snapshot-clone",
                post({
                    let calls = calls.clone();
                    move || {
                        calls
                            .lock()
                            .unwrap()
                            .push("POST /api/v1/snapshot-clone".to_string());
                        async {
                            (
                                StatusCode::OK,
                                axum::Json(serde_json::json!({ "status": "ok" })),
                            )
                                .into_response()
                        }
                    }
                }),
            )
            .route(
                "/api/v1/dataset-promote",
                post({
                    let calls = calls.clone();
                    move || {
                        calls
                            .lock()
                            .unwrap()
                            .push("POST /api/v1/dataset-promote".to_string());
                        async {
                            (
                                StatusCode::OK,
                                axum::Json(serde_json::json!({ "status": "ok" })),
                            )
                                .into_response()
                        }
                    }
                }),
            )
            .route(
                "/api/v1/snapshot-holds",
                post(|| async { StatusCode::OK }).delete(|| async { StatusCode::OK }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}"), calls)
    }

    /// A fake agent with no datasets and one zvol target.
    async fn zvol_target_agent(zvol: &str) -> String {
        use axum::routing::get;
        use tokio::net::TcpListener;
        let zvol = zvol.to_string();
        let app = axum::Router::new()
            .route(
                "/api/v1/datasets",
                get(|| async { axum::Json(serde_json::json!([])) }),
            )
            .route(
                "/api/v1/zvols",
                get(move || {
                    let zvol = zvol.clone();
                    async move { axum::Json(serde_json::json!([{ "name": zvol }])) }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    fn state_with_agent(url: &str) -> Arc<AppState> {
        let mut state = AppState::for_test("test-secret");
        state.agent = Some(Arc::new(
            crate::agent::Client::new(url, "", "").expect("client"),
        ));
        Arc::new(state)
    }

    #[tokio::test]
    async fn dataset_mutations_refuse_a_locked_encrypted_dataset() {
        let (url, _calls) = lifecycle_agent(
            serde_json::json!([
                {
                    "name": "tank/enc",
                    "mountpoint": "/var/mnt/tank/enc",
                    "encryption": "aes-256-gcm",
                    "keystatus": "unavailable",
                    "encryptionRoot": "tank/enc"
                }
            ]),
            serde_json::json!([]),
        )
        .await;
        let state = state_with_agent(&url);
        let client = state.agent.clone().unwrap();

        let response = require_mutable_dataset(&state, &client, "tank/enc")
            .await
            .expect_err("locked datasets are refused");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains("locked"), "{body}");
        assert!(body.contains("Unlock"), "{body}");
    }

    #[tokio::test]
    async fn dataset_property_mutations_are_audited() {
        use crate::auth::UserInfo;
        use axum::body::Body;
        use axum::http::Request;
        use axum::middleware;
        use axum::routing::put;
        use tower::ServiceExt;

        let state = Arc::new(AppState::for_test("test-secret"));
        let app = axum::Router::new()
            .route("/api/datasets/{name}", put(datasets_put))
            .layer(middleware::from_fn_with_state(
                state.clone(),
                crate::audit::middleware,
            ))
            .with_state(state.clone());

        let mut request = Request::builder()
            .method(axum::http::Method::PUT)
            .uri("/api/datasets/tank%2Fdata")
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"options":{"mountpoint":"/"}}"#))
            .unwrap();
        request.extensions_mut().insert(Arc::new(UserInfo {
            username: "boss".to_string(),
            groups: vec!["naslos_admins".to_string()],
            email: String::new(),
            display_name: String::new(),
        }));
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let records = state
            .audit
            .query(&crate::audit::AuditQuery::default())
            .expect("audit query")
            .records;
        assert_eq!(records.len(), 2, "begin + end: {records:?}");
        assert_eq!(records[0]["action"]["phase"], "begin");
        assert_eq!(records[0]["action"]["name"], "datasets.update");
        assert_eq!(records[0]["action"]["target"], "tank%2Fdata");
        assert_eq!(records[1]["action"]["phase"], "end");
        assert_eq!(records[1]["outcome"]["httpStatus"], 400);
    }

    fn plain_ds(name: &str) -> serde_json::Value {
        serde_json::json!({
            "name": name,
            "used": "1K",
            "avail": "1T",
            "refer": "512",
            "mountpoint": format!("/var/mnt/{name}"),
            "usedBytes": 512,
            "referencedBytes": 256,
            "mounted": true,
            "encryption": "off",
            "keystatus": "none"
        })
    }

    #[tokio::test]
    async fn rollback_handler_completes_without_deadlock() {
        let (url, calls) = lifecycle_agent(
            serde_json::json!([plain_ds("tank/data")]),
            serde_json::json!([]),
        )
        .await;
        let state = state_with_agent(&url);
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            datasets_rollback_post(
                State(state),
                Path("tank/data".to_string()),
                Body::from(r#"{"snapshot":"s1","confirm":"s1","destroyNewer":false}"#),
            ),
        )
        .await
        .expect("rollback must not deadlock on the API lock");
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            calls
                .lock()
                .unwrap()
                .iter()
                .any(|call| call.contains("/api/v1/rollback/")),
            "{:?}",
            calls.lock().unwrap()
        );
    }

    #[tokio::test]
    async fn snapshot_destroy_and_rollback_require_the_typed_confirmation() {
        let (url, calls) = lifecycle_agent(
            serde_json::json!([plain_ds("tank/data")]),
            serde_json::json!([]),
        )
        .await;
        let state = state_with_agent(&url);

        let response = datasets_snapshots_delete(
            State(state.clone()),
            Path(("tank/data".to_string(), "s1".to_string())),
            Query(HashMap::new()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(
            calls.lock().unwrap().is_empty(),
            "no agent call before confirm"
        );

        let response = datasets_snapshots_delete(
            State(state.clone()),
            Path(("tank/data".to_string(), "s1".to_string())),
            Query(HashMap::from([(
                "confirm".to_string(),
                "tank/data@s2".to_string(),
            )])),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let response = datasets_rollback_post(
            State(state.clone()),
            Path("tank/data".to_string()),
            Body::from(r#"{"snapshot":"s1","confirm":"s2"}"#),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let response = datasets_rollback_post(
            State(state.clone()),
            Path("tank/data".to_string()),
            Body::from(r#"{"snapshot":"s1"}"#),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(
            calls.lock().unwrap().is_empty(),
            "no agent call before confirm"
        );
    }

    #[tokio::test]
    async fn locked_dataset_snapshots_are_listable() {
        let (url, _calls) = lifecycle_agent(
            serde_json::json!([{
                "name": "tank/enc",
                "used": "1K",
                "avail": "1T",
                "refer": "512",
                "mountpoint": "/var/mnt/tank/enc",
                "encryption": "aes-256-gcm",
                "keystatus": "unavailable",
                "encryptionRoot": "tank/enc"
            }]),
            serde_json::json!([{
                "name": "s1",
                "path": "tank/enc@s1",
                "creation": 100,
                "usedBytes": 1024,
                "referencedBytes": 512,
                "holds": [],
                "schedule": "",
                "scheduleOwned": false,
                "clones": []
            }]),
        )
        .await;
        let state = state_with_agent(&url);
        let response = datasets_snapshots_get(State(state), Path("tank/enc".to_string())).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body[0]["name"], "s1");
    }

    #[tokio::test]
    async fn clone_target_check_includes_zvols() {
        let url = zvol_target_agent("tank/data-zvol").await;
        let client = crate::agent::Client::new(&url, "", "").expect("client");
        assert!(
            dataset_or_zvol_exists(&client, "tank/data-zvol")
                .await
                .expect("listing"),
            "a zvol target must be detected"
        );
        assert!(!dataset_or_zvol_exists(&client, "tank/free")
            .await
            .expect("listing"));
    }

    #[tokio::test]
    async fn clone_refuses_the_source_name_and_an_existing_target() {
        let (url, calls) = lifecycle_agent(
            serde_json::json!([plain_ds("tank/data"), plain_ds("tank/taken")]),
            serde_json::json!([]),
        )
        .await;
        let state = state_with_agent(&url);
        let same = datasets_clone_post(
            State(state.clone()),
            Path("tank/data".to_string()),
            Body::from(r#"{"snapshot":"s1","target":"tank/data"}"#),
        )
        .await;
        assert_eq!(same.status(), StatusCode::BAD_REQUEST);

        let existing = datasets_clone_post(
            State(state.clone()),
            Path("tank/data".to_string()),
            Body::from(r#"{"snapshot":"s1","target":"tank/taken"}"#),
        )
        .await;
        assert_eq!(existing.status(), StatusCode::CONFLICT);
        assert!(
            calls.lock().unwrap().is_empty(),
            "no clone must reach the agent"
        );
    }

    fn rollback_body(snapshot: &str, acknowledge: bool) -> Body {
        Body::from(format!(
            r#"{{"snapshot":"{snapshot}","confirm":"{snapshot}","acknowledgeWriters":{acknowledge}}}"#
        ))
    }

    #[tokio::test]
    async fn rollback_requires_acknowledgement_for_an_enabled_share() {
        let (url, _calls) = lifecycle_agent(
            serde_json::json!([plain_ds("tank/data")]),
            serde_json::json!([]),
        )
        .await;
        let state = state_with_agent(&url);
        state
            .shares
            .lock()
            .unwrap()
            .create(&crate::shares::CreateShareRequest {
                name: "media".to_string(),
                path: "/var/mnt/tank/data".to_string(),
                enabled: Some(true),
                ..Default::default()
            })
            .expect("share");

        let refused = datasets_rollback_post(
            State(state.clone()),
            Path("tank/data".to_string()),
            rollback_body("s1", false),
        )
        .await;
        assert_eq!(refused.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(refused.into_body(), 4096)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&body).contains("acknowledgeWriters"));

        let accepted = datasets_rollback_post(
            State(state.clone()),
            Path("tank/data".to_string()),
            rollback_body("s1", true),
        )
        .await;
        assert_eq!(accepted.status(), StatusCode::OK);

        // Snapshot deletion has no live-writer risk and does not use the guard.
        let deleted = datasets_snapshots_delete(
            State(state),
            Path(("tank/data".to_string(), "s1".to_string())),
            Query(HashMap::from([(
                "confirm".to_string(),
                "tank/data@s1".to_string(),
            )])),
        )
        .await;
        assert_eq!(deleted.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn rollback_holds_the_dataset_lock_across_the_agent_call() {
        use axum::routing::{get, post};
        use tokio::net::TcpListener;
        let started = std::sync::Arc::new(tokio::sync::Notify::new());
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let app = axum::Router::new()
            .route(
                "/api/v1/pools",
                get(|| async {
                    axum::Json(serde_json::json!([{
                        "name": "tank", "size": "10T", "alloc": "1T", "free": "9T", "health": "ONLINE"
                    }]))
                }),
            )
            .route(
                "/api/v1/datasets",
                get(|| async { axum::Json(serde_json::json!([plain_ds("tank/data")])) }),
            )
            .route(
                "/api/v1/rollback/{*rest}",
                post({
                    let started = started.clone();
                    let release = release.clone();
                    move || {
                        let started = started.clone();
                        let release = release.clone();
                        async move {
                            started.notify_one();
                            release.notified().await;
                            (StatusCode::OK, axum::Json(serde_json::json!({ "status": "ok" })))
                        }
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let state = state_with_agent(&format!("http://{addr}"));
        let handler_state = state.clone();
        let handler = tokio::spawn(async move {
            datasets_rollback_post(
                State(handler_state),
                Path("tank/data".to_string()),
                rollback_body("s1", true),
            )
            .await
        });
        started.notified().await;
        // While the agent rollback is in flight the per-dataset API lock must
        // be held, so another mutation cannot acquire it.
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(80),
                lock_dataset("tank/data")
            )
            .await
            .is_err(),
            "rollback must hold the dataset lock across the agent call"
        );
        release.notify_one();
        let response = handler.await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        // Once the handler finishes the lock is released.
        let _guard =
            tokio::time::timeout(std::time::Duration::from_secs(1), lock_dataset("tank/data"))
                .await
                .expect("the dataset lock is released after the rollback");
    }

    #[tokio::test]
    async fn already_unlocked_resume_waits_for_the_root_lock() {
        use axum::routing::get;
        use tokio::net::TcpListener;
        let app = axum::Router::new().route(
            "/api/v1/encryption/status/{*rest}",
            get(|Path(name): Path<String>| async move {
                axum::Json(serde_json::json!({
                    "name": name,
                    "keystatus": "available",
                    "encryption": "aes-256-gcm",
                    "encryptionRoot": "tank/root",
                    "keyFormat": "raw"
                }))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let state = state_with_agent(&format!("http://{addr}"));
        let held = lock_dataset("tank/root").await;
        let handler_state = state.clone();
        let handler = tokio::spawn(async move {
            datasets_unlock_post(
                State(handler_state),
                Body::from(serde_json::json!({ "name": "tank/child" }).to_string()),
            )
            .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert!(
            !handler.is_finished(),
            "the already-unlocked path must wait for the encryption root lock"
        );
        drop(held);
        let response = tokio::time::timeout(std::time::Duration::from_secs(1), handler)
            .await
            .expect("unlock completes once the lock is free")
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn rollback_requires_acknowledgement_for_an_attached_app() {
        let (url, _calls) = lifecycle_agent(
            serde_json::json!([plain_ds("tank/data")]),
            serde_json::json!([]),
        )
        .await;
        let state = state_with_agent(&url);
        state
            .datasets_registry
            .add(crate::datasets::ManagedDataset {
                name: "media".to_string(),
                host_path: "/var/mnt/tank/data".to_string(),
                shared: false,
                warning_acknowledged: false,
                created_at: None,
                attached_to: Vec::new(),
            })
            .expect("registry entry");
        state
            .datasets_registry
            .attach("media", "sonarr")
            .expect("attach app");

        let refused = datasets_rollback_post(
            State(state.clone()),
            Path("tank/data".to_string()),
            rollback_body("s1", false),
        )
        .await;
        assert_eq!(refused.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(refused.into_body(), 4096)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&body).contains("sonarr"));

        let accepted = datasets_rollback_post(
            State(state),
            Path("tank/data".to_string()),
            rollback_body("s1", true),
        )
        .await;
        assert_eq!(accepted.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn rollback_refuses_a_running_replication_job() {
        let (url, calls) = lifecycle_agent(
            serde_json::json!([plain_ds("tank/data")]),
            serde_json::json!([]),
        )
        .await;
        let state = state_with_agent(&url);
        state
            .replication_jobs
            .remember_running_for_test("tank/data", "tank/backup");
        let response = datasets_rollback_post(
            State(state),
            Path("tank/data".to_string()),
            rollback_body("s1", true),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn rollback_refuses_a_vm_dataset_without_a_supervisor() {
        let (url, _calls) = lifecycle_agent(
            serde_json::json!([plain_ds("tank/vms/alpha")]),
            serde_json::json!([]),
        )
        .await;
        let state = state_with_agent(&url);
        let response = datasets_rollback_post(
            State(state),
            Path("tank/vms/alpha".to_string()),
            rollback_body("s1", true),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&body).contains("snapshots"));
    }

    #[tokio::test]
    async fn promote_refuses_a_non_clone_and_an_encrypted_clone() {
        let (url, calls) = lifecycle_agent(
            serde_json::json!([plain_ds("tank/plain")]),
            serde_json::json!([]),
        )
        .await;
        let state = state_with_agent(&url);
        let non_clone =
            datasets_promote_post(State(state.clone()), Path("tank/plain".to_string())).await;
        assert_eq!(non_clone.status(), StatusCode::CONFLICT);
        assert!(calls.lock().unwrap().is_empty());

        let mut encrypted = plain_ds("tank/enc-clone");
        encrypted["origin"] = serde_json::json!("tank/parent@snap");
        encrypted["encryption"] = serde_json::json!("aes-256-gcm");
        let (url, calls) =
            lifecycle_agent(serde_json::json!([encrypted]), serde_json::json!([])).await;
        let state = state_with_agent(&url);
        let encrypted =
            datasets_promote_post(State(state), Path("tank/enc-clone".to_string())).await;
        assert_eq!(encrypted.status(), StatusCode::CONFLICT);
        assert!(calls.lock().unwrap().is_empty());

        let mut clone = plain_ds("tank/data-clone");
        clone["origin"] = serde_json::json!("tank/data@s1");
        let (url, calls) = lifecycle_agent(serde_json::json!([clone]), serde_json::json!([])).await;
        let state = state_with_agent(&url);
        let promoted =
            datasets_promote_post(State(state), Path("tank/data-clone".to_string())).await;
        assert_eq!(promoted.status(), StatusCode::OK);
        assert_eq!(calls.lock().unwrap().len(), 1);
    }
}
