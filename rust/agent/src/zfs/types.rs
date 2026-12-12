//! Data types shared by the ZFS operations. JSON field names and ordering
//! mirror the Go agent's struct tags exactly (the API and Playwright suite are
//! the conformance oracle).

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// A ZFS pool, as returned by `GET /api/v1/pools`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Pool {
    pub name: String,
    pub size: String,
    pub alloc: String,
    pub free: String,
    pub health: String,
    #[serde(default)]
    pub topology: String,
    /// `disks` has no `omitempty` in Go, so it is present as `null` when the
    /// member list could not be read.
    #[serde(default)]
    pub disks: Option<Vec<String>>,
    #[serde(default)]
    pub mountpoint: String,
    /// `zpool list -Hp -o fragmentation`, when the pool reports it. `None` when
    /// the agent could not read it or `zpool` printed `-`; never a synthesized
    /// zero (FR-RPT-05).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fragmentation_percent: Option<f64>,
}

/// A ZFS dataset.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Dataset {
    pub name: String,
    pub used: String,
    pub avail: String,
    pub refer: String,
    pub mountpoint: String,
    /// Exact `used` bytes (`zfs list -p`); used to catch a send that captured
    /// nothing (AV-8).
    #[serde(rename = "usedBytes")]
    pub used_bytes: i64,
    /// Exact `refer` bytes (`zfs list -p`): the dataset's own referenced
    /// space, excluding snapshots and children. A `refquota` applies to this
    /// value rather than the snapshot-inclusive `used`, so quota alerting
    /// compares against it (FR-ALT-11).
    #[serde(default, rename = "referencedBytes")]
    pub referenced_bytes: i64,
    /// Whether the dataset is mounted in *this* process's mount namespace.
    pub mounted: bool,
    /// `zfs get encryption`: `off` for an unencrypted dataset, else the cipher.
    #[serde(default)]
    pub encryption: String,
    /// `zfs get keystatus`: `none` (not encrypted), `unavailable` (locked) or
    /// `available` (unlocked). The agent normalises ZFS's `-` to `none`.
    #[serde(default)]
    pub keystatus: String,
    /// The dataset whose key this dataset uses (`zfs get encryptionroot`).
    #[serde(default, rename = "encryptionRoot")]
    pub encryption_root: String,
    /// `zfs get keyformat`: `raw` or `passphrase` (`-` when unencrypted).
    #[serde(default, rename = "keyFormat")]
    pub key_format: String,
    /// `zfs get origin`: the `dataset@snapshot` a clone was created from, or
    /// empty when the dataset is not a clone.
    #[serde(default)]
    pub origin: String,
    /// ZFS's stable object GUID. The API binds a destroy (and the key Secret
    /// it deletes) to this value instead of the reusable dataset name.
    #[serde(default)]
    pub guid: String,
    /// `zfs get acltype`: the dataset's own ACL type (`posix` reported by
    /// OpenZFS, `off`, or `nfsv4`). Exposing it per dataset is what makes a
    /// mixed ACL tree visible (FR-ACL-08).
    #[serde(default)]
    pub acltype: String,
    /// Exact dataset `quota` in bytes, when one is set (`zfs list -p`).
    /// `None` means no quota; used to raise a near-full quota alert
    /// (FR-ALT-12). Always `None` for a listing that does not read it.
    #[serde(
        default,
        rename = "quotaBytes",
        skip_serializing_if = "Option::is_none"
    )]
    pub quota_bytes: Option<u64>,
    /// Exact dataset `refquota` in bytes, when one is set (`zfs list -p`).
    /// `None` means no refquota (FR-ALT-12).
    #[serde(
        default,
        rename = "refquotaBytes",
        skip_serializing_if = "Option::is_none"
    )]
    pub refquota_bytes: Option<u64>,
}

/// A dataset snapshot with the metadata the lifecycle UI and the rollback
/// guard need (FR-STO-18/19).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotDetail {
    /// Short snapshot name (the part after `@`).
    pub name: String,
    /// Full `dataset@snap` path.
    pub path: String,
    /// Creation time in Unix seconds (`zfs list -p`).
    pub creation: i64,
    #[serde(rename = "usedBytes")]
    pub used_bytes: i64,
    #[serde(rename = "referencedBytes")]
    pub referenced_bytes: i64,
    /// Hold tags on this snapshot, sorted.
    #[serde(default)]
    pub holds: Vec<String>,
    /// The owning storage schedule (`user:naslos:schedule`), empty for a user
    /// snapshot or one not created by the scheduler.
    #[serde(default)]
    pub schedule: String,
    /// Whether a storage schedule owns the snapshot (FR-STO-10).
    #[serde(rename = "scheduleOwned")]
    pub schedule_owned: bool,
    /// Datasets cloned from this snapshot (`zfs get clones`); a snapshot with
    /// a clone cannot be destroyed until the clone is promoted or destroyed.
    #[serde(default)]
    pub clones: Vec<String>,
}

/// A prepared Buddy Backup receive dataset (`POST /api/v1/buddy/store`).
///
/// The API maps `relative` (the dataset mountpoint relative to `/var/mnt`)
/// onto its fixed read-write pools mount; `mountpoint` is the host path the
/// agent validated and chowned to the API user.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BuddyStore {
    pub dataset: String,
    pub mountpoint: String,
    pub relative: String,
}

/// The encryption state of one dataset (`GET /api/v1/encryption/status/…`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EncryptionStatus {
    pub name: String,
    #[serde(default)]
    pub encryption: String,
    #[serde(default)]
    pub keystatus: String,
    #[serde(default, rename = "encryptionRoot")]
    pub encryption_root: String,
    /// `zfs get keyformat`: `raw` or `passphrase` (`-` for an unencrypted
    /// dataset). Lets the API decide how to transport the unlock secret.
    #[serde(default, rename = "keyFormat")]
    pub key_format: String,
    #[serde(default)]
    pub mounted: bool,
}

impl EncryptionStatus {
    /// Whether the dataset (or an ancestor) is encrypted.
    pub fn is_encrypted(&self) -> bool {
        !self.encryption.is_empty() && self.encryption != "off" && self.encryption != "-"
    }

    /// Whether the dataset key is wrapped by an operator passphrase.
    pub fn is_passphrase(&self) -> bool {
        self.key_format == "passphrase"
    }
}

/// `POST /api/v1/pools` request body.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PoolConfig {
    pub name: String,
    #[serde(default)]
    pub topology: String,
    #[serde(default)]
    pub disks: Vec<String>,
    #[serde(default)]
    pub cache: String,
    #[serde(default)]
    pub options: HashMap<String, String>,
}

/// A ZFS zvol (block volume), as returned by `GET /api/v1/zvols`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Zvol {
    pub name: String,
    /// Human-readable `volsize`.
    pub volsize: String,
    /// Exact `volsize` bytes (`zfs list -p`); resize compares against this.
    #[serde(rename = "volsizeBytes")]
    pub volsize_bytes: i64,
    /// Exact `volblocksize` bytes (`zfs list -p` prints numeric properties as bytes).
    pub volblocksize: String,
    #[serde(default)]
    pub compression: String,
    pub used: String,
    pub avail: String,
    pub refer: String,
    /// `encryption` property (`off` for a plain volume).
    #[serde(default)]
    pub encryption: String,
    /// `encryptionroot` property; empty for a plain volume.
    #[serde(default, rename = "encryptionRoot")]
    pub encryption_root: String,
}

/// A pool discovered by `zpool import` but not currently imported.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImportablePool {
    pub name: String,
    pub state: String,
    pub topology: String,
    /// No `omitempty` in Go: `null` when no disks were parsed.
    #[serde(default)]
    pub disks: Option<Vec<String>>,
}

/// Structured parse of `zpool status` for the health page.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PoolHealth {
    pub name: String,
    pub state: String,
    pub scan: String,
    pub errors: String,
    pub config: Vec<PoolDevice>,
    #[serde(rename = "ioStats")]
    pub io_stats: PoolIOStats,
    /// RAIDZ expansion progress, when the pool reports an `expand:` block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expand: Option<PoolExpand>,
    /// The top-level `special` (metadata) vdev group, when the pool has one.
    /// `config` keeps only data vdevs, so the pool page needs this explicitly
    /// to know whether the "Add Special Vdev" action is available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub special: Option<PoolDevice>,
    /// The pool's hot spares (members of the `spares` group), each with its
    /// `AVAIL`/`INUSE` state. Empty when the pool has none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spares: Vec<PoolDevice>,
    /// The pool's separate log (SLOG/ZIL) vdevs, each a top-level member of the
    /// `logs` group (a plain disk or a `mirror-N`). Empty when the pool has
    /// none (FR-STO-15).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub logs: Vec<PoolDevice>,
    /// The pool's cache (L2ARC) vdevs, when it has any. They are cache, not
    /// data: losing them loses no data, and they are never a replace/mirror
    /// target for the data tree (FR-STO-16).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub caches: Vec<PoolDevice>,
    /// The pool's `dedup` vdevs, when it has any. Like cache, they are not data
    /// vdevs and are classified separately (FR-STO-16).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dedup: Vec<PoolDevice>,
    /// Parsed `scan:` block: a scrub or resilver, in progress or finished
    /// (FR-STO-16). Absent when `zpool status` printed no scan line.
    #[serde(
        default,
        rename = "scanStatus",
        skip_serializing_if = "Option::is_none"
    )]
    pub scan_status: Option<PoolScan>,
}

/// The `scan:` block of `zpool status`, covering a scrub or a resilver.
///
/// In progress (a replace/resilver started by `zpool replace`):
/// ```text
///   scan: resilver in progress since Sun Jan  4 01:00:00 2026
///         1.2T / 3.4T scanned at 171M/s, 35.20% done, 00:42:00 to go
/// ```
/// Finished:
/// ```text
///   scan: scrub repaired 0B in 00:01:23 with 0 errors on Sun Nov 17 02:00:00 2024
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolScan {
    /// `scrub` or `resilver`.
    #[serde(default)]
    pub function: String,
    /// `in progress` or `completed`.
    #[serde(default)]
    pub state: String,
    #[serde(default, rename = "inProgress")]
    pub in_progress: bool,
    /// Percentage done without the `%`: `35.20`.
    #[serde(default)]
    pub percent: String,
    /// Scan rate (`171M/s`).
    #[serde(default)]
    pub rate: String,
    /// Estimated time remaining (`00:42:00`).
    #[serde(default)]
    pub remaining: String,
    /// The whole joined block, for display.
    #[serde(default)]
    pub detail: String,
}

/// The `expand:` block of `zpool status` (OpenZFS RAIDZ expansion).
///
/// In progress:
/// ```text
/// expand: expansion of raidz2-0 in progress since Sun Nov  17  18:48:14  2024
///         1.48T / 17.9T copied at 171M/s, 8.30% done, 1 days 03:56:00 to go
/// ```
/// Completed:
/// ```text
/// expand: expanded raidz1-0 copied 165M in 00:00:02, on Sat Nov 23 02:31:43 2024
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolExpand {
    /// The expanded vdev name, e.g. `raidz2-0`.
    #[serde(default)]
    pub vdev: String,
    /// `in progress` or `completed`.
    #[serde(default)]
    pub state: String,
    #[serde(default, rename = "inProgress")]
    pub in_progress: bool,
    /// Bytes copied so far (`1.48T`); empty when the line does not report it.
    #[serde(default)]
    pub copied: String,
    /// Bytes still to reflow (`17.9T`); empty for a completed expansion.
    #[serde(default)]
    pub total: String,
    /// Percentage done without the `%`: `8.30`.
    #[serde(default)]
    pub percent: String,
    /// Reflow rate (`171M/s`).
    #[serde(default)]
    pub rate: String,
    /// Estimated time remaining (`1 days 03:56:00`).
    #[serde(default)]
    pub remaining: String,
    /// Everything after `expand:` on the same and continuation lines.
    #[serde(default)]
    pub detail: String,
}

/// A single device in the pool config tree.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PoolDevice {
    pub name: String,
    pub state: String,
    pub read: String,
    pub write: String,
    pub cksum: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub devices: Option<Vec<PoolDevice>>,
}

/// A disk's membership and error counters from `zpool status`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ZfsDiskHealth {
    pub pool: String,
    pub vdev: String,
    pub state: String,
    #[serde(rename = "readErrors")]
    pub read_errors: u64,
    #[serde(rename = "writeErrors")]
    pub write_errors: u64,
    #[serde(rename = "cksumErrors")]
    pub cksum_errors: u64,
}

/// `zpool iostat` counters for a pool.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PoolIOStats {
    #[serde(rename = "readOps")]
    pub read_ops: String,
    #[serde(rename = "writeOps")]
    pub write_ops: String,
    #[serde(rename = "readBW")]
    pub read_bw: String,
    #[serde(rename = "writeBW")]
    pub write_bw: String,
}

/// A snapshot's identity: name plus GUID (the sender recognises its last send).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SnapshotInfo {
    #[serde(default)]
    pub dataset: String,
    pub name: String,
    pub guid: String,
    pub created: String,
}

/// A snapshot and the storage schedule that owns it, from the
/// `user:naslos:schedule` property. An unset property is an empty string.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotSchedule {
    pub path: String,
    #[serde(default)]
    pub schedule: String,
}

/// One `zfs send` invocation.
#[derive(Debug, Clone, Default)]
pub struct SendStreamOptions {
    pub dataset: String,
    pub to: String,
    pub from: String,
    /// Send encrypted records as-is (`-w`); a backup wants this.
    pub raw: bool,
    /// Include descendant datasets (`-r`, without properties). Local
    /// replication uses it when the request asks for a recursive copy.
    pub recursive: bool,
}
