//! Pool topology changes beyond `zpool add <vdev>`: RAIDZ expansion
//! (OpenZFS 2.3+, FR-STO-12), hot spares (FR-STO-13) and a mirrored special
//! (metadata) vdev (FR-STO-14).
//!
//! Every operation reuses the `add_vdev` guards — the pool must exist, the
//! disk must be a whole disk that resolves under `/dev`, it must belong to no
//! pool (active or exported) and it must not be mounted or held — and runs
//! `zpool` argv-only through the host runner. The pool's own vdev layout is
//! read from `zpool status`, never from a request string, so a caller cannot
//! name an arbitrary attach target.

use super::devices::{args2, disk_in_use, validate_pool_name};
use super::types::{PoolDevice, PoolHealth};
use super::{ZfsClient, ZPOOL_BIN};
use crate::invalid;
use crate::zfs::validation::{ZfsError, ZfsResult};

/// A disk count a mirror needs. The special vdev is mirror-only here because
/// a single-disk special vdev turns the pool's metadata into one point of
/// failure (FR-STO-14).
pub const SPECIAL_MIRROR_DISKS: usize = 2;

/// Failures a top-level vdev can tolerate: the parity/disk count minus one.
pub fn vdev_tolerance(name: &str, children: usize) -> u8 {
    let lowered = name.to_ascii_lowercase();
    if lowered.starts_with("mirror") {
        return children.saturating_sub(1).min(u8::MAX as usize) as u8;
    }
    if lowered.starts_with("raidz3") {
        return 3;
    }
    if lowered.starts_with("raidz2") {
        return 2;
    }
    if lowered.starts_with("raidz") {
        return 1;
    }
    // A single-disk (stripe) vdev tolerates no failure.
    0
}

/// The pool's data-vdev tolerance: the worst-case tolerance among its
/// top-level data vdevs. A pool with a RAIDZ2 vdev is treated as RAIDZ2 even
/// when it also has a stripe vdev, so the special mirror is compared against
/// the strongest data vdev.
pub fn data_tolerance(config: &[PoolDevice]) -> u8 {
    let Some(pool_row) = config.first() else {
        return 0;
    };
    pool_row
        .devices
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(|vdev| {
            let children = vdev
                .devices
                .as_deref()
                .map(<[PoolDevice]>::len)
                .unwrap_or(0);
            vdev_tolerance(&vdev.name, children)
        })
        .max()
        .unwrap_or(0)
}

/// The top-level RAIDZ vdevs of a pool (`raidz1-0`, `raidz2-0`, …).
pub fn raidz_vdevs(health: &PoolHealth) -> Vec<String> {
    let Some(pool_row) = health.config.first() else {
        return Vec::new();
    };
    pool_row
        .devices
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter(|vdev| vdev.name.to_ascii_lowercase().starts_with("raidz"))
        .map(|vdev| vdev.name.clone())
        .collect()
}

/// Whether `zpool status` reports a scrub or resilver in progress.
pub fn scrub_or_resilver_running(scan: &str) -> bool {
    let lowered = scan.to_ascii_lowercase();
    lowered.contains("scrub in progress") || lowered.contains("resilver in progress")
}

/// Why an attach-class mutation must wait, if the pool is busy.
///
/// The API refuses these too; the agent repeats the check so a direct agent
/// call cannot start a second reflow or a resilver race (defense in depth).
pub fn attach_blocker(health: &PoolHealth) -> Option<String> {
    if let Some(expand) = health.expand.as_ref() {
        if expand.in_progress {
            let vdev = if expand.vdev.is_empty() {
                "a RAIDZ vdev".to_string()
            } else {
                expand.vdev.clone()
            };
            return Some(format!(
                "a RAIDZ expansion of {vdev} is in progress ({}); wait for it to finish",
                if expand.percent.is_empty() {
                    expand.state.clone()
                } else {
                    format!("{}% done", expand.percent)
                }
            ));
        }
    }
    if scrub_or_resilver_running(&health.scan) {
        return Some(
            "a scrub or resilver is running; wait for it to finish before changing the vdev layout"
                .to_string(),
        );
    }
    None
}

/// The `spares` group's members from `zpool status`.
///
/// `parse_pool_health` splits the `spares` group out of `config` into
/// `PoolHealth.spares`; this is the flat name list.
pub fn spare_members(health: &PoolHealth) -> Vec<String> {
    health
        .spares
        .iter()
        .map(|member| member.name.clone())
        .collect()
}

/// Whether a group with this name (e.g. `special`) already exists at the top
/// level.
pub fn has_vdev_group(health: &PoolHealth, group: &str) -> bool {
    if group.eq_ignore_ascii_case("special") {
        return health.special.is_some();
    }
    if group.eq_ignore_ascii_case("spares") || group.eq_ignore_ascii_case("spare") {
        return !health.spares.is_empty();
    }
    if group.eq_ignore_ascii_case("logs") || group.eq_ignore_ascii_case("log") {
        return !health.logs.is_empty();
    }
    false
}

/// The top-level members of the pool's `logs` (SLOG/ZIL) group, as the vdev
/// names `zpool remove` accepts: a plain log disk (`sdf`) or a whole mirrored
/// log (`mirror-1`). Empty when the pool has no separate log (FR-STO-15).
pub fn log_vdevs(health: &PoolHealth) -> Vec<String> {
    health
        .logs
        .iter()
        .map(|member| member.name.clone())
        .collect()
}

/// The leaf disks under the pool's `logs` group (`sdf`, `sdg`, …), used to
/// match a caller's `/dev/...` path to the vdev that contains it.
pub fn log_leaf_disks(health: &PoolHealth) -> Vec<String> {
    let mut disks = Vec::new();
    for member in &health.logs {
        match member.devices.as_deref() {
            Some(children) => disks.extend(children.iter().map(|child| child.name.clone())),
            None => disks.push(member.name.clone()),
        }
    }
    disks
}

/// The last path component of a disk name (`/dev/sdf` -> `sdf`), so a spare
/// reported bare by `zpool status` matches the caller's `/dev/sdf` (and vice
/// versa) without being fooled by a different alias of the same node.
fn disk_basename(disk: &str) -> &str {
    let disk = disk.trim();
    match disk.rsplit_once('/') {
        Some((_, name)) if !name.is_empty() => name,
        _ => disk,
    }
}

/// Resolve a `zpool status` member name to a device node basename.
///
/// A member can be a bare node (`sdf`), a `/dev/...` path, or a
/// `/dev/disk/by-id/...` / `/dev/mapper/...` label. Bare nodes and labels are
/// resolved under `/dev`, never under the host root directly (`canonical_dev`
/// joins the path as given, so `sdf` would become `<host>/sdf`).
fn resolved_basename(host_root: &std::path::Path, name: &str) -> Option<String> {
    let name = name.trim();
    let candidate = if name.contains('/') {
        name.to_string()
    } else {
        format!("/dev/{name}")
    };
    super::devices::canonical_dev(host_root, &candidate)
        .ok()
        .map(|resolved| disk_basename(&resolved).to_string())
}

/// Whether `zpool status` marks this spare as currently in use by a failed
/// disk. Both spellings (`sdf`, `/dev/sdf`, `/dev/disk/by-id/...`) compare by
/// their final component.
pub fn spare_in_use(health: &PoolHealth, disk: &str) -> bool {
    let want = disk_basename(disk);
    health.spares.iter().any(|member| {
        disk_basename(&member.name) == want && member.state.eq_ignore_ascii_case("INUSE")
    })
}

impl ZfsClient {
    /// The pool's `zpool status`, parsed with its auxiliary vdev groups so the
    /// spare list and the `special` group are visible. A failed status read
    /// fails closed.
    pub(crate) async fn topology_health(&self, pool: &str) -> ZfsResult<PoolHealth> {
        let out = self
            .host_exec(ZPOOL_BIN, &args2("status", pool))
            .await
            .map_err(|e| {
                ZfsError::Other(format!(
                    "reading pool {pool} status before a vdev change: {}: {}",
                    e.output.trim(),
                    e.message
                ))
            })?;
        Ok(super::operations::parse_pool_health(pool, &out))
    }

    /// Attach ONE whole disk to an existing top-level RAIDZ vdev (OpenZFS
    /// RAIDZ expansion, FR-STO-12).
    ///
    /// `vdev` names a top-level `raidzN-M` from `zpool status`; when empty the
    /// pool must have exactly one RAIDZ vdev. The expansion is irreversible in
    /// the sense that it cannot be undone (`zpool attach` adds a disk and
    /// reflows data; there is no detach), so the API requires a typed
    /// confirmation before calling this.
    pub async fn expand_raidz_vdev(
        &self,
        pool: &str,
        vdev: &str,
        disk: &str,
        force: bool,
    ) -> ZfsResult<()> {
        validate_pool_name(pool)?;
        let disk = disk.trim();
        if disk.is_empty() {
            return Err(ZfsError::Validation("disk path is required".into()));
        }

        // The pool has to exist first.
        if self
            .host_exec(ZPOOL_BIN, &args2("list", pool))
            .await
            .is_err()
        {
            return Err(invalid!("pool {:?} not found", pool));
        }

        let _guard = self.mutation_lock.lock().await;
        let members = self.pool_members_strict().await?;
        let importable = self.importable_members().await?;
        let clean =
            self.normalize_disk_set_for_host(std::slice::from_ref(&disk.to_string()), &members)?;
        let dev = &clean[0];
        if let Some(owner) = importable.get(dev) {
            return Err(invalid!(
                "disk {} belongs to exported pool {:?}; import or destroy that pool first",
                dev,
                owner
            ));
        }
        if let Some(reason) = disk_in_use(&self.host_root, dev) {
            return Err(crate::conflict!(
                "refusing to add {dev} to pool {pool}: {reason}"
            ));
        }

        let health = self.topology_health(pool).await?;
        if let Some(reason) = attach_blocker(&health) {
            return Err(crate::conflict!("{reason}"));
        }
        let candidates = raidz_vdevs(&health);
        // An empty `vdev` selects the pool's only RAIDZ vdev; a pool with
        // several RAIDZ vdevs must name one, so the caller never guesses wrong.
        let target = if vdev.trim().is_empty() {
            match candidates.as_slice() {
                [only] => only.clone(),
                [] => {
                    return Err(invalid!(
                        "pool {pool} has no top-level raidz vdev to expand"
                    ))
                }
                many => {
                    return Err(invalid!(
                        "pool {pool} has several raidz vdevs ({}); name one to expand",
                        many.join(", ")
                    ))
                }
            }
        } else {
            let named = vdev.trim();
            if !candidates.iter().any(|candidate| candidate == named) {
                return Err(invalid!(
                    "pool {pool} has no top-level raidz vdev {:?} (found: {})",
                    named,
                    if candidates.is_empty() {
                        "none".to_string()
                    } else {
                        candidates.join(", ")
                    }
                ));
            }
            named.to_string()
        };

        let mut argv: Vec<String> = vec!["attach".into()];
        if force {
            argv.push("-f".into());
        }
        argv.push(pool.to_string());
        argv.push(target.clone());
        argv.push(dev.clone());

        match self.host_exec(ZPOOL_BIN, &argv).await {
            Ok(_) => Ok(()),
            Err(e) => Err(ZfsError::Other(format!(
                "expanding {} in pool {pool} with {dev}: {}: {}",
                target,
                e.output.trim(),
                e.message
            ))),
        }
    }

    /// Add one whole disk as a hot spare (`zpool add <pool> spare <disk>`).
    ///
    /// The `siderolabs/zfs` extension ships the `zed` binary but starts no ZED
    /// service (only `ext-zfs-service`), so the spare is NOT auto-activated on
    /// a fault: the operator replaces the failed disk by hand (FR-STO-13). The
    /// operation itself is still supported.
    pub async fn add_spare(&self, pool: &str, disk: &str, force: bool) -> ZfsResult<()> {
        validate_pool_name(pool)?;
        let disk = disk.trim();
        if disk.is_empty() {
            return Err(ZfsError::Validation("disk path is required".into()));
        }
        if self
            .host_exec(ZPOOL_BIN, &args2("list", pool))
            .await
            .is_err()
        {
            return Err(invalid!("pool {:?} not found", pool));
        }

        let _guard = self.mutation_lock.lock().await;
        let members = self.pool_members_strict().await?;
        let importable = self.importable_members().await?;
        let clean =
            self.normalize_disk_set_for_host(std::slice::from_ref(&disk.to_string()), &members)?;
        let dev = &clean[0];
        if let Some(owner) = importable.get(dev) {
            return Err(invalid!(
                "disk {} belongs to exported pool {:?}; import or destroy that pool first",
                dev,
                owner
            ));
        }
        if let Some(reason) = disk_in_use(&self.host_root, dev) {
            return Err(crate::conflict!(
                "refusing to add {dev} as a spare to pool {pool}: {reason}"
            ));
        }

        let health = self.topology_health(pool).await?;
        if health.expand.as_ref().is_some_and(|e| e.in_progress) {
            return Err(crate::conflict!(
                "a RAIDZ expansion is in progress on pool {pool}; add the spare after it finishes"
            ));
        }

        let mut argv: Vec<String> = vec!["add".into()];
        if force {
            argv.push("-f".into());
        }
        argv.push(pool.to_string());
        argv.push("spare".into());
        argv.push(dev.clone());

        match self.host_exec(ZPOOL_BIN, &argv).await {
            Ok(_) => Ok(()),
            Err(e) => Err(ZfsError::Other(format!(
                "adding spare {dev} to pool {pool}: {}: {}",
                e.output.trim(),
                e.message
            ))),
        }
    }

    /// Remove an idle hot spare (`zpool remove <pool> <spare>`).
    ///
    /// Only a member of the `spares` group may be removed, and only while it
    /// is idle: removing a spare that is currently serving a failed disk would
    /// tear the standing replacement out of the pool.
    pub async fn remove_spare(&self, pool: &str, disk: &str) -> ZfsResult<()> {
        validate_pool_name(pool)?;
        let disk = disk.trim();
        if disk.is_empty() {
            return Err(ZfsError::Validation("spare disk is required".into()));
        }

        let _guard = self.mutation_lock.lock().await;
        let health = self.topology_health(pool).await?;
        let spares = spare_members(&health);
        // `zpool status` names a spare by the path stored in its label: a bare
        // node (`sdf`) for a created pool, but `/dev/disk/by-id/...` or
        // `/dev/mapper/...` for an imported one. Match the caller's path three
        // ways — exactly as printed, by literal basename, or by resolving both
        // to the real device node — so every spelling the API accepts finds the
        // member `zpool status` printed, and hand `zpool remove` that name.
        let caller_base = disk_basename(disk);
        let caller_node = resolved_basename(&self.host_root, disk);
        let member = spares
            .iter()
            .find(|spare| {
                if spare.as_str() == disk || disk_basename(spare) == caller_base {
                    return true;
                }
                match (&caller_node, resolved_basename(&self.host_root, spare)) {
                    (Some(want), Some(got)) => *want == got,
                    _ => false,
                }
            })
            .cloned();
        let Some(member) = member else {
            return Err(invalid!(
                "disk {} is not a spare of pool {pool} (spares: {})",
                disk,
                if spares.is_empty() {
                    "none".to_string()
                } else {
                    spares.join(", ")
                }
            ));
        };
        if spare_in_use(&health, &member) {
            return Err(crate::conflict!(
                "spare {member} is currently in use for a failed disk; replace the failed disk first"
            ));
        }

        match self
            .host_exec(ZPOOL_BIN, &args(&["remove", pool, &member]))
            .await
        {
            Ok(_) => Ok(()),
            Err(e) => Err(ZfsError::Other(format!(
                "removing spare {disk} from pool {pool}: {}: {}",
                e.output.trim(),
                e.message
            ))),
        }
    }

    /// Add a mirrored special (metadata) vdev: `zpool add <pool> special
    /// mirror <d1> <d2>` (FR-STO-14).
    ///
    /// If the pool's data vdevs tolerate more than one failure, the special
    /// mirror has less redundancy than the data; that is allowed only with
    /// `confirm` equal to the pool name. On a RAIDZ pool the special vdev can
    /// never be removed and losing it loses the pool; the API and UI state
    /// that before the call.
    pub async fn add_special_vdev(
        &self,
        pool: &str,
        disks: &[String],
        confirm: &str,
    ) -> ZfsResult<()> {
        validate_pool_name(pool)?;
        if disks.len() != SPECIAL_MIRROR_DISKS {
            return Err(invalid!(
                "a special vdev must be a mirror of exactly {SPECIAL_MIRROR_DISKS} disks, got {}",
                disks.len()
            ));
        }
        if self
            .host_exec(ZPOOL_BIN, &args2("list", pool))
            .await
            .is_err()
        {
            return Err(invalid!("pool {:?} not found", pool));
        }

        let _guard = self.mutation_lock.lock().await;
        let health = self.topology_health(pool).await?;
        if let Some(reason) = attach_blocker(&health) {
            return Err(crate::conflict!("{reason}"));
        }
        if has_vdev_group(&health, "special") {
            return Err(invalid!(
                "pool {pool} already has a special vdev; ZFS allows only one"
            ));
        }
        let tolerance = data_tolerance(&health.config);
        if tolerance > 1 && confirm.trim() != pool {
            return Err(invalid!(
                "the data vdevs of {pool} tolerate {tolerance} disk failures but the special mirror tolerates only one; losing the special vdev loses the pool. Repeat the pool name to confirm"
            ));
        }

        let members = self.pool_members_strict().await?;
        let importable = self.importable_members().await?;
        let clean = self.normalize_disk_set_for_host(disks, &members)?;
        for dev in &clean {
            if let Some(owner) = importable.get(dev) {
                return Err(invalid!(
                    "disk {} belongs to exported pool {:?}; import or destroy that pool first",
                    dev,
                    owner
                ));
            }
            if let Some(reason) = disk_in_use(&self.host_root, dev) {
                return Err(crate::conflict!(
                    "refusing to add {dev} to pool {pool}: {reason}"
                ));
            }
        }

        let mut argv: Vec<String> = vec!["add".into(), pool.to_string()];
        argv.push("special".into());
        argv.push("mirror".into());
        argv.extend(clean);

        match self.host_exec(ZPOOL_BIN, &argv).await {
            Ok(_) => Ok(()),
            Err(e) => Err(ZfsError::Other(format!(
                "adding a special mirror to pool {pool}: {}: {}",
                e.output.trim(),
                e.message
            ))),
        }
    }

    /// Add one whole disk as a separate log (SLOG/ZIL) vdev:
    /// `zpool add <pool> log <dev>` (FR-STO-15).
    ///
    /// This reuses the `add_spare` guards: the pool must exist, the disk must
    /// belong to no active or exported pool, it must not be mounted/held, and a
    /// RAIDZ expansion may not be in flight. The operation is optional and
    /// reversible in the sense that an idle log can be removed, but a pool only
    /// gets one `logs` group.
    pub async fn add_log_vdev(&self, pool: &str, disk: &str, force: bool) -> ZfsResult<()> {
        validate_pool_name(pool)?;
        let disk = disk.trim();
        if disk.is_empty() {
            return Err(ZfsError::Validation("disk path is required".into()));
        }
        if self
            .host_exec(ZPOOL_BIN, &args2("list", pool))
            .await
            .is_err()
        {
            return Err(invalid!("pool {:?} not found", pool));
        }

        let _guard = self.mutation_lock.lock().await;
        let health = self.topology_health(pool).await?;
        if health.expand.as_ref().is_some_and(|e| e.in_progress) {
            return Err(crate::conflict!(
                "a RAIDZ expansion is in progress on pool {pool}; add the log vdev after it finishes"
            ));
        }
        if has_vdev_group(&health, "logs") {
            return Err(invalid!(
                "pool {pool} already has a separate log (SLOG) vdev; ZFS allows only one logs group"
            ));
        }

        let members = self.pool_members_strict().await?;
        let importable = self.importable_members().await?;
        let clean =
            self.normalize_disk_set_for_host(std::slice::from_ref(&disk.to_string()), &members)?;
        let dev = &clean[0];
        if let Some(owner) = importable.get(dev) {
            return Err(invalid!(
                "disk {} belongs to exported pool {:?}; import or destroy that pool first",
                dev,
                owner
            ));
        }
        if let Some(reason) = disk_in_use(&self.host_root, dev) {
            return Err(crate::conflict!(
                "refusing to add {dev} as a log vdev to pool {pool}: {reason}"
            ));
        }

        let mut argv: Vec<String> = vec!["add".into()];
        if force {
            argv.push("-f".into());
        }
        argv.push(pool.to_string());
        argv.push("log".into());
        argv.push(dev.clone());

        match self.host_exec(ZPOOL_BIN, &argv).await {
            Ok(_) => Ok(()),
            Err(e) => Err(ZfsError::Other(format!(
                "adding log vdev {dev} to pool {pool}: {}: {}",
                e.output.trim(),
                e.message
            ))),
        }
    }

    /// Remove a separate log vdev: `zpool remove <pool> <log>` (FR-STO-15).
    ///
    /// Only a plain, top-level log member (a single disk, not a mirrored group)
    /// may be removed, matched against the pool's `logs` group. Removing a whole
    /// `mirror-N` log group is refused: the caller must name the log device, and
    /// a failed/removed member of a log mirror is a `zpool replace`, not a
    /// `zpool remove`. A disk not in the `logs` group is refused so this route
    /// can never tear out a data vdev.
    pub async fn remove_log_vdev(&self, pool: &str, disk: &str) -> ZfsResult<()> {
        validate_pool_name(pool)?;
        let disk = disk.trim();
        if disk.is_empty() {
            return Err(ZfsError::Validation("log disk is required".into()));
        }

        let _guard = self.mutation_lock.lock().await;
        let health = self.topology_health(pool).await?;
        let logs = log_vdevs(&health);
        if logs.is_empty() {
            return Err(invalid!("pool {pool} has no separate log (SLOG) vdev"));
        }
        if let Some(reason) = attach_blocker(&health) {
            return Err(crate::conflict!("{reason}"));
        }

        // `zpool status` names a log member by the path stored in its label: a
        // bare node (`sdf`) for a created pool, `/dev/disk/by-id/...` for an
        // imported one, or a `mirror-N` group row. Match the caller's path by
        // basename or resolved device node, and hand `zpool remove` the printed
        // name.
        let caller_base = disk_basename(disk);
        let caller_node = resolved_basename(&self.host_root, disk);
        let member = logs
            .iter()
            .find(|log| {
                if log.as_str() == disk || disk_basename(log) == caller_base {
                    return true;
                }
                match (&caller_node, resolved_basename(&self.host_root, log)) {
                    (Some(want), Some(got)) => *want == got,
                    _ => false,
                }
            })
            .cloned();
        let Some(member) = member else {
            return Err(invalid!(
                "disk {} is not a plain log member of pool {pool} (logs: {}); a mirrored log is replaced, not removed",
                disk,
                logs.join(", ")
            ));
        };
        if member.to_ascii_lowercase().starts_with("mirror") {
            return Err(invalid!(
                "{member} is a mirrored log vdev; remove a plain log disk, or replace a failed log member with zpool replace"
            ));
        }

        match self
            .host_exec(ZPOOL_BIN, &args(&["remove", pool, &member]))
            .await
        {
            Ok(_) => Ok(()),
            Err(e) => Err(ZfsError::Other(format!(
                "removing log vdev {disk} from pool {pool}: {}: {}",
                e.output.trim(),
                e.message
            ))),
        }
    }
}

/// `[a, b]` as `Vec<String>` (kept local so the module does not depend on the
/// private helpers of `operations`).
fn args(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(name: &str, state: &str, children: &[&str]) -> PoolDevice {
        PoolDevice {
            name: name.to_string(),
            state: state.to_string(),
            devices: if children.is_empty() {
                None
            } else {
                Some(
                    children
                        .iter()
                        .map(|c| PoolDevice {
                            name: c.to_string(),
                            state: "ONLINE".to_string(),
                            ..Default::default()
                        })
                        .collect(),
                )
            },
            ..Default::default()
        }
    }

    fn health(config: Vec<PoolDevice>) -> PoolHealth {
        PoolHealth {
            name: "tank".to_string(),
            config,
            ..Default::default()
        }
    }

    #[test]
    fn tolerance_matches_the_parity_of_each_vdev_type() {
        assert_eq!(vdev_tolerance("raidz1-0", 4), 1);
        assert_eq!(vdev_tolerance("raidz2-0", 6), 2);
        assert_eq!(vdev_tolerance("raidz3-0", 8), 3);
        assert_eq!(vdev_tolerance("raidz2-1", 1), 2);
        assert_eq!(vdev_tolerance("mirror-0", 2), 1);
        assert_eq!(vdev_tolerance("mirror-1", 3), 2);
        assert_eq!(vdev_tolerance("sdb", 0), 0);
    }

    #[test]
    fn raidz_vdevs_lists_top_level_raidz_groups_only() {
        let h = health(vec![device(
            "tank",
            "ONLINE",
            &["/dev/sdb", "raidz2-0", "raidz1-1", "mirror-0"],
        )]);
        // Children listed without nested devices are leaves; the raidz rows
        // are still top-level vdevs by name.
        assert_eq!(raidz_vdevs(&h), vec!["raidz2-0", "raidz1-1"]);
    }

    #[test]
    fn data_tolerance_is_the_worst_data_vdev() {
        let h = health(vec![device("tank", "ONLINE", &["mirror-0", "raidz3-0"])]);
        // Children have no leaves in this fixture; tolerance still comes from
        // the vdev names, so RAIDZ3 wins.
        assert_eq!(data_tolerance(&h.config), 3);
    }

    #[test]
    fn attach_blocker_reports_expansion_then_scan() {
        let mut h = health(vec![device("tank", "ONLINE", &["raidz2-0"])]);
        assert!(attach_blocker(&h).is_none());
        h.expand = Some(crate::zfs::types::PoolExpand {
            vdev: "raidz2-0".to_string(),
            state: "in progress".to_string(),
            in_progress: true,
            percent: "8.30".to_string(),
            ..Default::default()
        });
        let reason = attach_blocker(&h).expect("expansion blocks");
        assert!(reason.contains("raidz2-0"), "{reason}");
        assert!(reason.contains("8.30%"), "{reason}");

        h.expand = None;
        h.scan = "resilver in progress since Sun Jan  4 01:00:00 2026".to_string();
        let reason = attach_blocker(&h).expect("resilver blocks");
        assert!(reason.contains("scrub or resilver"), "{reason}");
    }

    fn spare(name: &str, state: &str) -> PoolDevice {
        PoolDevice {
            name: name.to_string(),
            state: state.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn spare_members_are_read_from_the_spares_group() {
        let mut h = health(vec![device("tank", "ONLINE", &["raidz1-0"])]);
        h.spares = vec![spare("sdf", "AVAIL")];
        assert_eq!(spare_members(&h), vec!["sdf"]);
        assert!(!spare_in_use(&h, "sdf"));
        assert!(has_vdev_group(&h, "spares"));
        assert!(!has_vdev_group(&h, "special"));
    }

    #[test]
    fn an_in_use_spare_is_detected_across_dev_aliases() {
        let mut h = health(vec![device("tank", "ONLINE", &["raidz1-0"])]);
        // `zpool status` prints the bare node; the caller passes `/dev/sdf`.
        h.spares = vec![spare("sdf", "INUSE")];
        // `zpool status` may print the bare node while the caller passes the
        // `/dev/` path; both compare by final component.
        assert!(spare_in_use(&h, "/dev/sdf"));
        assert!(spare_in_use(&h, "sdf"));

        // An available spare of the same node is not "in use".
        h.spares = vec![spare("sdf", "AVAIL")];
        assert!(!spare_in_use(&h, "/dev/sdf"));
        assert!(!spare_in_use(&h, "sdf"));

        // A different node is never matched.
        h.spares = vec![spare("sdf", "INUSE")];
        assert!(!spare_in_use(&h, "/dev/sda"));
    }

    #[test]
    fn has_vdev_group_reads_the_dedicated_special_and_spares_fields() {
        let mut h = health(vec![device("tank", "ONLINE", &["raidz2-0"])]);
        assert!(!has_vdev_group(&h, "special"));
        h.special = Some(PoolDevice {
            name: "special".to_string(),
            devices: Some(vec![spare("mirror-1", "ONLINE")]),
            ..Default::default()
        });
        assert!(has_vdev_group(&h, "special"));
    }
}
