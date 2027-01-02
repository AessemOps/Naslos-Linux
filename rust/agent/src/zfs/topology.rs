//! Pool topology changes beyond `zpool add <vdev>`: RAIDZ expansion
//! (OpenZFS 2.3+, FR-STO-12), hot spares (FR-STO-13), a mirrored special
//! (metadata) vdev (FR-STO-14), a separate log (FR-STO-15) and disk
//! replacement (`replace`/`offline`/`online`/`attach`/`detach`, FR-STO-16).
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

/// The `cache` (L2ARC) group's members from `zpool status`.
pub fn cache_members(health: &PoolHealth) -> Vec<String> {
    health
        .caches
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
    if group.eq_ignore_ascii_case("cache") || group.eq_ignore_ascii_case("caches") {
        return !health.caches.is_empty();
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

/// A real disk member of a pool, with the top-level vdev it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskMember {
    /// The member name exactly as `zpool status` printed it.
    pub name: String,
    pub state: String,
    /// The top-level vdev label (`mirror-0`, `raidz2-0`) or, for a stripe, the
    /// pool name. Used to tell a mirror member from a RAIDZ member.
    pub vdev: String,
    /// `mirror`, `raidz`, `stripe`, `special`, `log` or `spare` (lowercased).
    pub kind: String,
}

/// Recursively flatten a vdev subtree into its leaf disks.
fn collect_members(dev: &PoolDevice, vdev: &str, kind: &str, out: &mut Vec<DiskMember>) {
    match dev.devices.as_deref() {
        Some(children) if !children.is_empty() => {
            for child in children {
                collect_members(child, vdev, kind, out);
            }
        }
        _ => out.push(DiskMember {
            name: dev.name.clone(),
            state: dev.state.clone(),
            vdev: vdev.to_string(),
            kind: kind.to_string(),
        }),
    }
}

/// Every real disk member of a pool, across the data tree and the auxiliary
/// groups. Group rows (`mirror-N`, `raidzN-M`, `spares`) are not members.
///
/// The top-level kind is taken from the vdev name so a caller can require a
/// mirror member (detach) or refuse a RAIDZ member where only expansion
/// applies. The daemon never trusts a caller-supplied vdev name; it resolves
/// one from this list.
pub fn disk_members(health: &PoolHealth) -> Vec<DiskMember> {
    let mut members = Vec::new();
    let pool = health.name.as_str();
    if let Some(pool_row) = health.config.first() {
        for vdev in pool_row.devices.as_deref().unwrap_or_default() {
            let lower = vdev.name.to_ascii_lowercase();
            let kind = if lower.starts_with("mirror") {
                "mirror"
            } else if lower.starts_with("raidz") {
                "raidz"
            } else {
                "stripe"
            };
            // A single-disk top-level vdev is itself a leaf and keeps the pool
            // name as its vdev label.
            if vdev
                .devices
                .as_deref()
                .map(<[PoolDevice]>::is_empty)
                .unwrap_or(true)
            {
                members.push(DiskMember {
                    name: vdev.name.clone(),
                    state: vdev.state.clone(),
                    vdev: pool.to_string(),
                    kind: kind.to_string(),
                });
            } else {
                collect_members(vdev, &vdev.name, kind, &mut members);
            }
        }
    }
    if let Some(special) = health.special.as_ref() {
        for vdev in special.devices.as_deref().unwrap_or_default() {
            if vdev
                .devices
                .as_deref()
                .map(<[PoolDevice]>::is_empty)
                .unwrap_or(true)
            {
                members.push(DiskMember {
                    name: vdev.name.clone(),
                    state: vdev.state.clone(),
                    vdev: special.name.clone(),
                    kind: "special".to_string(),
                });
            } else {
                collect_members(vdev, &vdev.name, "special", &mut members);
            }
        }
    }
    for member in &health.logs {
        if member
            .devices
            .as_deref()
            .map(<[PoolDevice]>::is_empty)
            .unwrap_or(true)
        {
            members.push(DiskMember {
                name: member.name.clone(),
                state: member.state.clone(),
                vdev: "logs".to_string(),
                kind: "log".to_string(),
            });
        } else {
            collect_members(member, &member.name, "log", &mut members);
        }
    }
    for spare in &health.spares {
        members.push(DiskMember {
            name: spare.name.clone(),
            state: spare.state.clone(),
            vdev: "spares".to_string(),
            kind: "spare".to_string(),
        });
    }
    // Cache (L2ARC) and dedup vdevs are classified separately so they are
    // never offered as a data replace/attach target (FR-STO-16). They are
    // still listed so their members can be identified and refused explicitly.
    for cache in &health.caches {
        if cache
            .devices
            .as_deref()
            .map(<[PoolDevice]>::is_empty)
            .unwrap_or(true)
        {
            members.push(DiskMember {
                name: cache.name.clone(),
                state: cache.state.clone(),
                vdev: "cache".to_string(),
                kind: "cache".to_string(),
            });
        } else {
            collect_members(cache, &cache.name, "cache", &mut members);
        }
    }
    for dedup in &health.dedup {
        if dedup
            .devices
            .as_deref()
            .map(<[PoolDevice]>::is_empty)
            .unwrap_or(true)
        {
            members.push(DiskMember {
                name: dedup.name.clone(),
                state: dedup.state.clone(),
                vdev: "dedup".to_string(),
                kind: "dedup".to_string(),
            });
        } else {
            collect_members(dedup, &dedup.name, "dedup", &mut members);
        }
    }
    members
}

/// Whether `printed` and `caller` name the same device (`sdb`, `/dev/sdb`,
/// `/dev/disk/by-id/...`), comparing the literal basename and, when both
/// resolve, the real device node.
///
/// A file-backed vdev (a drill pool: `/var/mnt/drill/d1.img`, or a Talos
/// `/var/...` path) is NOT a `/dev` node: two files that happen to share a
/// basename (`.../a/d1.img` vs `.../b/d1.img`) are different vdevs, so a
/// non-`/dev` path is compared by its full normalized path only.
fn same_device(host_root: &std::path::Path, printed: &str, caller: &str) -> bool {
    let printed = printed.trim();
    let caller = caller.trim();
    if printed == caller {
        return true;
    }
    let file_path = |name: &str| name.contains('/') && !name.starts_with("/dev/");
    if file_path(printed) || file_path(caller) {
        // Compare canonicalized absolute paths; never fall back to a basename.
        return match (
            normalize_abs_path(host_root, printed),
            normalize_abs_path(host_root, caller),
        ) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        };
    }
    if disk_basename(printed) == disk_basename(caller) {
        return true;
    }
    match (
        resolved_basename(host_root, printed),
        resolved_basename(host_root, caller),
    ) {
        (Some(want), Some(got)) => want == got,
        _ => false,
    }
}

/// Resolve a path as the agent sees it. A `/dev` node or a bare node is
/// resolved under the host root; a file path is resolved as given, falling
/// back to the literal trimmed path when it does not exist yet (so a member
/// that `zpool status` printed still matches the caller's identical string).
fn normalize_abs_path(host_root: &std::path::Path, name: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    if let Ok(resolved) = super::devices::canonical_dev(host_root, name) {
        return Some(resolved);
    }
    Some(name.to_string())
}

/// Resolve a caller's device name to the exact name `zpool status` printed.
pub fn resolve_member(
    host_root: &std::path::Path,
    health: &PoolHealth,
    disk: &str,
) -> Option<DiskMember> {
    disk_members(health)
        .into_iter()
        .find(|member| same_device(host_root, &member.name, disk))
}

/// The top-level data vdevs that accept a mirror `attach` (FR-STO-16): an
/// existing mirror, or a single-disk stripe that becomes a mirror. RAIDZ has
/// its own expansion route (FR-STO-12) and is deliberately excluded.
pub fn mirror_attach_targets(health: &PoolHealth) -> Vec<String> {
    let Some(pool_row) = health.config.first() else {
        return Vec::new();
    };
    pool_row
        .devices
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter(|vdev| {
            let lower = vdev.name.to_ascii_lowercase();
            if lower.starts_with("raidz") {
                return false;
            }
            lower.starts_with("mirror")
                || vdev
                    .devices
                    .as_deref()
                    .map(<[PoolDevice]>::is_empty)
                    .unwrap_or(true)
        })
        .map(|vdev| vdev.name.clone())
        .collect()
}

/// Resolve a caller-named attach target to a vdev `zpool attach` accepts.
///
/// An empty name selects the only mirror/stripe vdev; several vdevs must be
/// named. A leaf inside a mirror is accepted and mapped to its mirror vdev.
pub fn resolve_attach_target(
    host_root: &std::path::Path,
    health: &PoolHealth,
    requested: &str,
) -> ZfsResult<String> {
    let candidates = mirror_attach_targets(health);
    if requested.trim().is_empty() {
        return match candidates.as_slice() {
            [only] => Ok(only.clone()),
            [] => Err(invalid!(
                "pool {} has no mirror or single-disk vdev to attach a disk to",
                health.name
            )),
            many => Err(invalid!(
                "pool {} has several vdevs that can take an attached disk ({}); name one",
                health.name,
                many.join(", ")
            )),
        };
    }
    let requested = requested.trim();
    if let Some(exact) = candidates.iter().find(|candidate| *candidate == requested) {
        return Ok(exact.clone());
    }
    // A mirror member can be named directly; attach to its mirror vdev.
    if let Some(member) = disk_members(health)
        .into_iter()
        .find(|m| m.kind == "mirror" && same_device(host_root, &m.name, requested))
    {
        return Ok(member.vdev);
    }
    Err(invalid!(
        "pool {} has no mirror or single-disk vdev {:?} that can take an attached disk (use the RAIDZ expansion action for a raidz vdev)",
        health.name,
        requested
    ))
}

/// Whether a state is a usable ("healthy") member for redundancy counting.
///
/// `ONLINE` is healthy. `DEGRADED` is a usable member of a vdev but already
/// reduced; for detaching we count only members that are not `OFFLINE`,
/// `FAULTED`, `UNAVAIL` or `REMOVED` so that removing a leg never takes the
/// mirror below two usable legs. A spare (`AVAIL`/`INUSE`) is not part of a
/// vdev's redundancy.
fn is_usable(state: &str) -> bool {
    !matches!(
        state.to_ascii_uppercase().as_str(),
        "OFFLINE" | "FAULTED" | "UNAVAIL" | "REMOVED"
    )
}

/// How many usable legs a mirror/raidz/stripe vdev has among its direct disk
/// members. Used to refuse offlining the last healthy leg (D) and detaching
/// down to a single leg (E).
fn usable_siblings(health: &PoolHealth, member: &DiskMember) -> usize {
    disk_members(health)
        .into_iter()
        .filter(|m| m.vdev == member.vdev && m.kind == member.kind)
        .filter(|m| is_usable(&m.state))
        .count()
}

/// Whether a member may be taken offline. A spare is removed, not offlined;
/// the only disk of a stripe cannot be offlined; and the last usable leg of a
/// mirror/raidz cannot be offlined (that would fault the vdev). Offlining any
/// member of a single-disk `special`/`log` group is likewise refused.
pub fn offline_blocker(health: &PoolHealth, member: &DiskMember) -> Option<String> {
    match member.kind.as_str() {
        "spare" => Some(format!(
            "{} is a hot spare; remove it instead of taking it offline",
            member.name
        )),
        // A stripe vdev has exactly one disk: offlining it faults that vdev.
        "stripe" => Some(
            "it is the only disk of its vdev; taking it offline would fault the vdev".to_string(),
        ),
        // A single-disk special/log/cache/dedup group has no sibling to keep
        // serving. A dedup vdev holds the dedup table the pool needs to read
        // its data, so offlining its only member can fault the pool.
        "special" | "log" | "cache" | "dedup" if !has_usable_sibling(health, member) => Some(
            format!(
                "{} is the only usable disk of its {kind} vdev; taking it offline would fault the group",
                member.name,
                kind = member.kind
            ),
        ),
        // Refuse to remove the last usable leg of a redundant vdev. Taking an
        // already-faulted/offline leg offline changes nothing, so it is allowed.
        "mirror" | "raidz" if is_usable(&member.state) && usable_siblings(health, member) <= 1 => {
            Some(format!(
                "{} is the last usable disk of its {} vdev; taking it offline would fault it",
                member.name,
                member.vdev
            ))
        }
        _ => None,
    }
}

/// Whether the member's group has at least one other usable disk.
fn has_usable_sibling(health: &PoolHealth, member: &DiskMember) -> bool {
    usable_siblings(health, member) > 1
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
    /// service (only `ext-zfs-service`). A spare is consumed by the API health
    /// watcher only on a pool that opted into `naslos:spare-autoreplace`, and
    /// otherwise the operator replaces the failed disk by hand (FR-STO-13).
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

    /// Add an L2ARC read cache device (`zpool add [-f] <pool> cache <disk>`).
    pub async fn add_cache(&self, pool: &str, disk: &str, force: bool) -> ZfsResult<()> {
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
                "refusing to add {dev} as a cache device to pool {pool}: {reason}"
            ));
        }

        let health = self.topology_health(pool).await?;
        if health.expand.as_ref().is_some_and(|e| e.in_progress) {
            return Err(crate::conflict!(
                "a RAIDZ expansion is in progress on pool {pool}; add the cache device after it finishes"
            ));
        }

        let mut argv: Vec<String> = vec!["add".into()];
        if force {
            argv.push("-f".into());
        }
        argv.push(pool.to_string());
        argv.push("cache".into());
        argv.push(dev.clone());

        match self.host_exec(ZPOOL_BIN, &argv).await {
            Ok(_) => Ok(()),
            Err(e) => Err(ZfsError::Other(format!(
                "adding cache device {dev} to pool {pool}: {}: {}",
                e.output.trim(),
                e.message
            ))),
        }
    }

    /// Remove an L2ARC cache device (`zpool remove <pool> <cache>`).
    ///
    /// Only a member of the `cache` group may be removed so this endpoint can
    /// never accidentally touch data, log, or special vdevs.
    pub async fn remove_cache(&self, pool: &str, disk: &str) -> ZfsResult<()> {
        validate_pool_name(pool)?;
        let disk = disk.trim();
        if disk.is_empty() {
            return Err(ZfsError::Validation("cache disk is required".into()));
        }

        let _guard = self.mutation_lock.lock().await;
        let health = self.topology_health(pool).await?;
        let caches = cache_members(&health);
        let caller_base = disk_basename(disk);
        let caller_node = resolved_basename(&self.host_root, disk);
        let member = caches
            .iter()
            .find(|cache| {
                if cache.as_str() == disk || disk_basename(cache) == caller_base {
                    return true;
                }
                match (&caller_node, resolved_basename(&self.host_root, cache)) {
                    (Some(want), Some(got)) => *want == got,
                    _ => false,
                }
            })
            .cloned();
        let Some(member) = member else {
            return Err(invalid!(
                "disk {} is not a cache device of pool {pool} (caches: {})",
                disk,
                if caches.is_empty() {
                    "none".to_string()
                } else {
                    caches.join(", ")
                }
            ));
        };

        match self
            .host_exec(ZPOOL_BIN, &args(&["remove", pool, &member]))
            .await
        {
            Ok(_) => Ok(()),
            Err(e) => Err(ZfsError::Other(format!(
                "removing cache device {disk} from pool {pool}: {}: {}",
                e.output.trim(),
                e.message
            ))),
        }
    }

    /// Read current ZFS ARC statistics and the configured `zfs_arc_max` limit.
    pub fn read_arc_limits(&self) -> ZfsResult<ArcLimits> {
        read_arc_limits_at(&self.host_root)
    }

    /// Update `/sys/module/zfs/parameters/zfs_arc_max` at runtime.
    ///
    /// `0` resets ZFS to its automatic default; otherwise `max_bytes` must be
    /// at least 256 MiB and leave at least 1 GiB of RAM for the OS/cluster.
    pub fn set_arc_max(&self, max_bytes: u64) -> ZfsResult<ArcLimits> {
        set_arc_max_at(&self.host_root, max_bytes)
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
        if let Some(reason) = attach_blocker(&health) {
            return Err(crate::conflict!("{reason}"));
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

    // ---- Disk replacement and per-vdev lifecycle (FR-STO-16) --------------

    /// Replace a failed/offline member with a whole disk, or with itself in
    /// place: `zpool replace [-f] <pool> <old> <new>`.
    ///
    /// `old` MUST be a member read from `zpool status` (never an arbitrary
    /// string). An empty `new` replaces in place, which is the usual flow when
    /// the failed disk was swapped in the same slot; otherwise `new` is a free
    /// whole disk, or a hot spare of the *same* pool (which zpool consumes).
    /// A running RAIDZ expansion blocks the replace; a scrub or resilver does
    /// not, because the replace itself queues a resilver.
    pub async fn replace_disk(
        &self,
        pool: &str,
        old: &str,
        new: &str,
        force: bool,
    ) -> ZfsResult<()> {
        validate_pool_name(pool)?;
        let old = old.trim();
        let new = new.trim();
        if old.is_empty() {
            return Err(ZfsError::Validation("the failed disk is required".into()));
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
        if let Some(expand) = health.expand.as_ref().filter(|e| e.in_progress) {
            let vdev = if expand.vdev.is_empty() {
                "a RAIDZ vdev".to_string()
            } else {
                expand.vdev.clone()
            };
            return Err(crate::conflict!(
                "a RAIDZ expansion of {vdev} is in progress on pool {pool}; wait for it to finish before replacing a disk"
            ));
        }
        let old_member = resolve_member(&self.host_root, &health, old)
            .ok_or_else(|| invalid!("disk {} is not a member of pool {pool}", old))?;

        let new_arg = if new.is_empty() {
            None
        } else {
            // A hot spare of this pool is a legitimate `zpool replace` target:
            // zpool consumes it into the vdev. Do not apply the foreign-pool
            // ownership guard to it.
            let spare = disk_members(&health).into_iter().find(|member| {
                member.kind == "spare" && same_device(&self.host_root, &member.name, new)
            });
            if let Some(spare) = spare {
                if spare_in_use(&health, &spare.name) {
                    return Err(crate::conflict!(
                        "spare {} is already serving a failed disk",
                        spare.name
                    ));
                }
                self.validate_whole_disk(new)?;
                Some(spare.name)
            } else {
                let members = self.pool_members_strict().await?;
                let importable = self.importable_members().await?;
                let clean = self.normalize_disk_set_for_host(
                    std::slice::from_ref(&new.to_string()),
                    &members,
                )?;
                let dev = clean[0].clone();
                if let Some(owner) = importable.get(&dev) {
                    return Err(invalid!(
                        "disk {} belongs to exported pool {:?}; import or destroy that pool first",
                        dev,
                        owner
                    ));
                }
                if let Some(reason) = disk_in_use(&self.host_root, &dev) {
                    return Err(crate::conflict!(
                        "refusing to replace with {dev} in pool {pool}: {reason}"
                    ));
                }
                Some(dev)
            }
        };

        if let Some(new_arg) = new_arg.as_ref() {
            if same_device(&self.host_root, new_arg, &old_member.name) {
                return Err(invalid!(
                    "the replacement disk {} is the failed disk itself",
                    new_arg
                ));
            }
        }

        let mut argv: Vec<String> = vec!["replace".into()];
        if force {
            argv.push("-f".into());
        }
        argv.push(pool.to_string());
        argv.push(old_member.name.clone());
        if let Some(new_arg) = new_arg {
            argv.push(new_arg);
        }

        match self.host_exec(ZPOOL_BIN, &argv).await {
            Ok(_) => Ok(()),
            Err(e) => Err(ZfsError::Other(format!(
                "replacing {} in pool {pool}: {}: {}",
                old_member.name,
                e.output.trim(),
                e.message
            ))),
        }
    }

    /// Take a member offline: `zpool offline [-t] <pool> <device>`.
    ///
    /// The target must be a real member read from `zpool status`. A spare is
    /// removed rather than offlined, and a stripe's only data disk is refused
    /// because offlining it would fault the pool.
    pub async fn offline_disk(&self, pool: &str, disk: &str, temporary: bool) -> ZfsResult<()> {
        validate_pool_name(pool)?;
        let disk = disk.trim();
        if disk.is_empty() {
            return Err(ZfsError::Validation("disk is required".into()));
        }

        let _guard = self.mutation_lock.lock().await;
        let health = self.topology_health(pool).await?;
        let member = resolve_member(&self.host_root, &health, disk)
            .ok_or_else(|| invalid!("disk {} is not a member of pool {pool}", disk))?;
        if member.state.eq_ignore_ascii_case("OFFLINE") {
            return Err(invalid!("disk {} is already offline", member.name));
        }
        if let Some(reason) = offline_blocker(&health, &member) {
            return Err(invalid!("cannot offline {}: {reason}", member.name));
        }

        let mut argv: Vec<String> = vec!["offline".into()];
        if temporary {
            argv.push("-t".into());
        }
        argv.push(pool.to_string());
        argv.push(member.name.clone());

        match self.host_exec(ZPOOL_BIN, &argv).await {
            Ok(_) => Ok(()),
            Err(e) => Err(ZfsError::Other(format!(
                "taking {} offline in pool {pool}: {}: {}",
                member.name,
                e.output.trim(),
                e.message
            ))),
        }
    }

    /// Bring a member back online: `zpool online [-e] <pool> <device>`.
    pub async fn online_disk(&self, pool: &str, disk: &str, expand: bool) -> ZfsResult<()> {
        validate_pool_name(pool)?;
        let disk = disk.trim();
        if disk.is_empty() {
            return Err(ZfsError::Validation("disk is required".into()));
        }

        let _guard = self.mutation_lock.lock().await;
        let health = self.topology_health(pool).await?;
        let member = resolve_member(&self.host_root, &health, disk)
            .ok_or_else(|| invalid!("disk {} is not a member of pool {pool}", disk))?;
        if member.kind == "spare" {
            return Err(invalid!(
                "{} is a hot spare; a spare is removed or replaces a disk, it is not brought online",
                member.name
            ));
        }
        if member.state.eq_ignore_ascii_case("ONLINE") {
            return Err(invalid!("disk {} is already online", member.name));
        }

        let mut argv: Vec<String> = vec!["online".into()];
        if expand {
            argv.push("-e".into());
        }
        argv.push(pool.to_string());
        argv.push(member.name.clone());

        match self.host_exec(ZPOOL_BIN, &argv).await {
            Ok(_) => Ok(()),
            Err(e) => Err(ZfsError::Other(format!(
                "bringing {} online in pool {pool}: {}: {}",
                member.name,
                e.output.trim(),
                e.message
            ))),
        }
    }

    /// Attach a whole disk to an existing mirror (or convert a single-disk
    /// vdev into a mirror): `zpool attach [-f] <pool> <vdev> <new>`.
    ///
    /// The target is resolved from `zpool status` (a mirror or stripe vdev, or
    /// one of its members); RAIDZ is refused because that is expansion
    /// (FR-STO-12), not a mirror attach. The new disk passes the FR-STO-08
    /// guards, and a running scrub/resilver/expansion blocks the attach.
    pub async fn attach_disk(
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
        let target = resolve_attach_target(&self.host_root, &health, vdev)?;

        let members = self.pool_members_strict().await?;
        let importable = self.importable_members().await?;
        let clean =
            self.normalize_disk_set_for_host(std::slice::from_ref(&disk.to_string()), &members)?;
        let dev = clean[0].clone();
        if let Some(owner) = importable.get(&dev) {
            return Err(invalid!(
                "disk {} belongs to exported pool {:?}; import or destroy that pool first",
                dev,
                owner
            ));
        }
        if let Some(reason) = disk_in_use(&self.host_root, &dev) {
            return Err(crate::conflict!(
                "refusing to attach {dev} to pool {pool}: {reason}"
            ));
        }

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
                "attaching {dev} to {target} in pool {pool}: {}: {}",
                e.output.trim(),
                e.message
            ))),
        }
    }

    /// Detach a disk from a mirror: `zpool detach <pool> <device>`.
    ///
    /// Only a member of a top-level mirror may be detached; a RAIDZ member, a
    /// stripe disk, a spare or a log/special member is refused. A scrub,
    /// resilver or expansion in flight blocks it.
    pub async fn detach_disk(&self, pool: &str, disk: &str) -> ZfsResult<()> {
        validate_pool_name(pool)?;
        let disk = disk.trim();
        if disk.is_empty() {
            return Err(ZfsError::Validation("disk is required".into()));
        }

        let _guard = self.mutation_lock.lock().await;
        let health = self.topology_health(pool).await?;
        let member = resolve_member(&self.host_root, &health, disk)
            .ok_or_else(|| invalid!("disk {} is not a member of pool {pool}", disk))?;
        if member.kind != "mirror" {
            return Err(invalid!(
                "disk {} is not a member of a mirror vdev in pool {pool}; only a mirror member can be detached",
                member.name
            ));
        }
        if let Some(reason) = attach_blocker(&health) {
            return Err(crate::conflict!("{reason}"));
        }
        let mirror_disks = disk_members(&health)
            .into_iter()
            .filter(|m| m.kind == "mirror" && m.vdev == member.vdev)
            .count();
        if mirror_disks < 2 {
            return Err(invalid!(
                "mirror {} has fewer than two disks; there is nothing to detach",
                member.vdev
            ));
        }
        // Detaching the last usable leg would leave the mirror with only
        // faulted/offline legs; refuse before zpool fails opaquely (E).
        if is_usable(&member.state) && usable_siblings(&health, &member) <= 1 {
            return Err(invalid!(
                "{} is the last usable disk of mirror {}; detaching it would leave the mirror without a healthy leg",
                member.name,
                member.vdev
            ));
        }

        match self
            .host_exec(ZPOOL_BIN, &args(&["detach", pool, &member.name]))
            .await
        {
            Ok(_) => Ok(()),
            Err(e) => Err(ZfsError::Other(format!(
                "detaching {} from pool {pool}: {}: {}",
                member.name,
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

/// Current ZFS ARC usage and configured `zfs_arc_max` limit.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ArcLimits {
    /// Current ARC size in bytes (`size` in `arcstats`).
    #[serde(rename = "sizeBytes")]
    pub size_bytes: u64,
    /// Effective ARC maximum in bytes (`c_max` in `arcstats`).
    #[serde(rename = "effectiveMaxBytes")]
    pub effective_max_bytes: u64,
    /// Configured `/sys/module/zfs/parameters/zfs_arc_max` (`0` = automatic).
    #[serde(rename = "configuredMaxBytes")]
    pub configured_max_bytes: u64,
    /// Total host RAM in bytes from `/proc/meminfo` (0 if unavailable).
    #[serde(rename = "memTotalBytes")]
    pub mem_total_bytes: u64,
}

const MIN_ARC_MAX_BYTES: u64 = 256 * 1024 * 1024;
const OS_HEADROOM_BYTES: u64 = 1024 * 1024 * 1024;

fn parse_proc_memtotal_bytes(meminfo: &str) -> u64 {
    for line in meminfo.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            if let Some(kb) = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<u64>().ok())
            {
                return kb.saturating_mul(1024);
            }
        }
    }
    0
}

fn parse_arcstats(raw: &str) -> (u64, u64) {
    let mut size = 0u64;
    let mut c_max = 0u64;
    for line in raw.lines() {
        let mut cols = line.split_whitespace();
        let Some(name) = cols.next() else {
            continue;
        };
        let _type = cols.next();
        let Some(val) = cols.next().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        match name {
            "size" => size = val,
            "c_max" => c_max = val,
            _ => {}
        }
    }
    (size, c_max)
}

pub fn read_arc_limits_at(host_root: &std::path::Path) -> ZfsResult<ArcLimits> {
    let param_path = host_root.join("sys/module/zfs/parameters/zfs_arc_max");
    let configured_raw = std::fs::read_to_string(&param_path)
        .map_err(|e| ZfsError::Other(format!("reading {}: {e}", param_path.display())))?;
    let configured_max_bytes = configured_raw
        .trim()
        .parse::<u64>()
        .map_err(|e| ZfsError::Other(format!("parsing {}: {e}", param_path.display())))?;
    let (size_bytes, effective_max_bytes) =
        std::fs::read_to_string(host_root.join("proc/spl/kstat/zfs/arcstats"))
            .map(|raw| parse_arcstats(&raw))
            .unwrap_or((0, 0));
    let mem_total_bytes = std::fs::read_to_string(host_root.join("proc/meminfo"))
        .map(|raw| parse_proc_memtotal_bytes(&raw))
        .unwrap_or(0);
    Ok(ArcLimits {
        size_bytes,
        effective_max_bytes,
        configured_max_bytes,
        mem_total_bytes,
    })
}

pub fn set_arc_max_at(host_root: &std::path::Path, max_bytes: u64) -> ZfsResult<ArcLimits> {
    let mem_total = std::fs::read_to_string(host_root.join("proc/meminfo"))
        .map(|raw| parse_proc_memtotal_bytes(&raw))
        .unwrap_or(0);
    if max_bytes != 0 {
        if max_bytes < MIN_ARC_MAX_BYTES {
            return Err(ZfsError::Validation(format!(
                "maxBytes must be 0 (automatic) or at least {MIN_ARC_MAX_BYTES} bytes (256 MiB)"
            )));
        }
        if mem_total <= OS_HEADROOM_BYTES {
            return Err(ZfsError::Other(
                "cannot determine sufficient host RAM from /proc/meminfo to set a custom ARC maximum"
                    .into(),
            ));
        }
        if max_bytes > mem_total - OS_HEADROOM_BYTES {
            return Err(ZfsError::Validation(format!(
                "maxBytes ({max_bytes}) must leave at least 1 GiB of RAM free for the host (total: {mem_total})"
            )));
        }
    }
    let param_path = host_root.join("sys/module/zfs/parameters/zfs_arc_max");
    std::fs::write(&param_path, format!("{max_bytes}\n"))
        .map_err(|e| ZfsError::Other(format!("writing {}: {e}", param_path.display())))?;
    read_arc_limits_at(host_root)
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

    fn mirror_health() -> PoolHealth {
        let leaf = |name: &str, state: &str| PoolDevice {
            name: name.to_string(),
            state: state.to_string(),
            ..Default::default()
        };
        PoolHealth {
            name: "tank".to_string(),
            config: vec![PoolDevice {
                name: "tank".to_string(),
                state: "DEGRADED".to_string(),
                devices: Some(vec![
                    PoolDevice {
                        name: "mirror-0".to_string(),
                        state: "DEGRADED".to_string(),
                        devices: Some(vec![leaf("sdb", "ONLINE"), leaf("sdc", "FAULTED")]),
                        ..Default::default()
                    },
                    leaf("sdd", "ONLINE"),
                ]),
                ..Default::default()
            }],
            spares: vec![spare("sdf", "AVAIL")],
            ..Default::default()
        }
    }

    #[test]
    fn disk_members_distinguish_mirror_legs_stripes_and_spares() {
        let members = disk_members(&mirror_health());
        let kinds: Vec<(&str, &str)> = members
            .iter()
            .map(|m| (m.name.as_str(), m.kind.as_str()))
            .collect();
        assert_eq!(
            kinds,
            vec![
                ("sdb", "mirror"),
                ("sdc", "mirror"),
                ("sdd", "stripe"),
                ("sdf", "spare")
            ]
        );
        assert_eq!(members[1].vdev, "mirror-0");
    }

    #[test]
    fn mirror_attach_targets_exclude_raidz_and_resolve_a_mirror_member() {
        let h = mirror_health();
        assert_eq!(mirror_attach_targets(&h), vec!["mirror-0", "sdd"]);
        let root = std::path::Path::new("/nonexistent-host");
        assert_eq!(
            resolve_attach_target(root, &h, "mirror-0").unwrap(),
            "mirror-0"
        );
        // A mirror member resolves to its mirror vdev.
        assert_eq!(resolve_attach_target(root, &h, "sdb").unwrap(), "mirror-0");

        let raidz = health(vec![device("tank", "ONLINE", &["raidz2-0"])]);
        assert!(mirror_attach_targets(&raidz).is_empty());
        assert!(resolve_attach_target(root, &raidz, "raidz2-0").is_err());
    }

    #[test]
    fn offline_blocker_refuses_a_spare_and_the_only_stripe() {
        let h = mirror_health();
        let root = std::path::Path::new("/nonexistent-host");
        let spare = resolve_member(root, &h, "sdf").unwrap();
        assert!(offline_blocker(&h, &spare).is_some());

        let mut single = health(vec![device("tank", "ONLINE", &[])]);
        single.config[0].devices = Some(vec![PoolDevice {
            name: "sdb".to_string(),
            state: "ONLINE".to_string(),
            ..Default::default()
        }]);
        let member = resolve_member(root, &single, "sdb").unwrap();
        assert!(offline_blocker(&single, &member).is_some());
    }

    #[test]
    fn disk_members_classify_cache_and_dedup_separately_from_data() {
        let mut h = mirror_health();
        h.caches = vec![PoolDevice {
            name: "sdcache".to_string(),
            state: "ONLINE".to_string(),
            ..Default::default()
        }];
        h.dedup = vec![PoolDevice {
            name: "sddedup".to_string(),
            state: "ONLINE".to_string(),
            ..Default::default()
        }];
        let members = disk_members(&h);
        let cache = members
            .iter()
            .find(|m| m.name == "sdcache")
            .expect("cache member present");
        assert_eq!(cache.kind, "cache", "cache is not a data vdev");
        let dedup = members
            .iter()
            .find(|m| m.name == "sddedup")
            .expect("dedup member present");
        assert_eq!(dedup.kind, "dedup", "dedup is not a data vdev");
        // Neither is offered as a mirror attach target.
        assert!(!mirror_attach_targets(&h).iter().any(|t| t == "sdcache"));
        assert!(!mirror_attach_targets(&h).iter().any(|t| t == "sddedup"));
    }

    #[test]
    fn offline_blocker_refuses_the_last_healthy_mirror_leg() {
        let h = mirror_health();
        let root = std::path::Path::new("/nonexistent-host");
        // mirror_health: sdb ONLINE, sdc FAULTED. sdb is the last usable leg.
        let healthy = resolve_member(root, &h, "sdb").unwrap();
        assert!(
            offline_blocker(&h, &healthy).is_some(),
            "offlining the only ONLINE leg would fault the mirror"
        );
        // The already-faulted leg can be offlined (it is not usable anyway).
        let faulted = resolve_member(root, &h, "sdc").unwrap();
        assert!(
            offline_blocker(&h, &faulted).is_none(),
            "a faulted leg is not the last usable leg"
        );
    }

    #[test]
    fn resolve_member_matches_a_file_backed_vdev_path() {
        // A drill pool created from files: `zpool status` prints the file path
        // as the member name. The caller must be able to name it (offline,
        // in-place replace) without it being mistaken for a /dev basename.
        let mut h = mirror_health();
        h.config[0].devices = Some(vec![PoolDevice {
            name: "mirror-0".to_string(),
            state: "DEGRADED".to_string(),
            devices: Some(vec![
                PoolDevice {
                    name: "/var/mnt/drill/d1.img".to_string(),
                    state: "ONLINE".to_string(),
                    ..Default::default()
                },
                PoolDevice {
                    name: "/var/mnt/drill/d2.img".to_string(),
                    state: "FAULTED".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        }]);
        h.spares = Vec::new();
        let root = std::path::Path::new("/nonexistent-host");

        let member = resolve_member(root, &h, "/var/mnt/drill/d2.img")
            .expect("the file-path member must resolve");
        assert_eq!(member.name, "/var/mnt/drill/d2.img");
        assert_eq!(member.kind, "mirror");

        // Same basename, different directory is a DIFFERENT vdev, not a match.
        assert!(
            resolve_member(root, &h, "/var/mnt/other/d2.img").is_none(),
            "a same-basename file in another directory must not match"
        );
    }

    #[test]
    fn offline_blocker_refuses_the_only_disk_of_a_single_special_and_log() {
        let mut h = mirror_health();
        h.special = Some(PoolDevice {
            name: "special".to_string(),
            state: "ONLINE".to_string(),
            devices: Some(vec![PoolDevice {
                name: "sdx1".to_string(),
                state: "ONLINE".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        });
        h.logs = vec![PoolDevice {
            name: "sdy1".to_string(),
            state: "ONLINE".to_string(),
            ..Default::default()
        }];
        let root = std::path::Path::new("/nonexistent-host");
        for disk in ["sdx1", "sdy1"] {
            let member = resolve_member(root, &h, disk).unwrap();
            assert!(
                offline_blocker(&h, &member).is_some(),
                "the only disk of a single {disk} group must not go offline"
            );
        }
    }

    #[test]
    fn offline_blocker_refuses_a_single_dedup_vdev() {
        // A dedup vdev holds the dedup table the pool needs to read its data,
        // so the only member must not be offlined (guarded exactly like
        // `special`).
        let mut h = mirror_health();
        h.dedup = vec![PoolDevice {
            name: "sdz1".to_string(),
            state: "ONLINE".to_string(),
            ..Default::default()
        }];
        let root = std::path::Path::new("/nonexistent-host");
        let only = resolve_member(root, &h, "sdz1").unwrap();
        assert_eq!(only.kind, "dedup");
        assert!(
            offline_blocker(&h, &only).is_some(),
            "offlining the only disk of a dedup vdev would fault the pool"
        );
    }

    #[test]
    fn offline_blocker_refuses_the_last_usable_leg_of_a_mirrored_dedup_vdev() {
        // A two-leg dedup mirror may lose one leg, but its last usable leg
        // must be refused (the sibling rule applied to dedup).
        let mut h = mirror_health();
        h.dedup = vec![PoolDevice {
            name: "mirror-dedup".to_string(),
            state: "DEGRADED".to_string(),
            devices: Some(vec![
                PoolDevice {
                    name: "sdz1".to_string(),
                    state: "ONLINE".to_string(),
                    ..Default::default()
                },
                PoolDevice {
                    name: "sdz2".to_string(),
                    state: "FAULTED".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        }];
        let root = std::path::Path::new("/nonexistent-host");
        let healthy = resolve_member(root, &h, "sdz1").unwrap();
        assert_eq!(healthy.kind, "dedup");
        assert!(
            offline_blocker(&h, &healthy).is_some(),
            "the last usable leg of a dedup mirror must not go offline"
        );
    }

    #[test]
    fn arc_limits_reads_and_validates_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("sys/module/zfs/parameters")).unwrap();
        std::fs::create_dir_all(root.join("proc/spl/kstat/zfs")).unwrap();
        std::fs::write(root.join("sys/module/zfs/parameters/zfs_arc_max"), "0\n").unwrap();
        std::fs::write(
            root.join("proc/spl/kstat/zfs/arcstats"),
            "name type data\nsize 4 1073741824\nc_max 4 8589934592\n",
        )
        .unwrap();
        // 16 GiB RAM
        std::fs::write(root.join("proc/meminfo"), "MemTotal:       16777216 kB\n").unwrap();

        let initial = read_arc_limits_at(root).unwrap();
        assert_eq!(initial.size_bytes, 1_073_741_824);
        assert_eq!(initial.effective_max_bytes, 8_589_934_592);
        assert_eq!(initial.configured_max_bytes, 0);
        assert_eq!(initial.mem_total_bytes, 16 * 1024 * 1024 * 1024);

        // Too small (< 256 MiB) rejected.
        assert!(set_arc_max_at(root, 64 * 1024 * 1024).is_err());
        // Leaves < 1 GiB headroom rejected.
        assert!(set_arc_max_at(root, 16 * 1024 * 1024 * 1024 - 512 * 1024 * 1024).is_err());

        // Valid 4 GiB limit accepted and persisted.
        let updated = set_arc_max_at(root, 4 * 1024 * 1024 * 1024).unwrap();
        assert_eq!(updated.configured_max_bytes, 4 * 1024 * 1024 * 1024);

        // Reset to 0 (automatic) accepted.
        let reset = set_arc_max_at(root, 0).unwrap();
        assert_eq!(reset.configured_max_bytes, 0);

        // Missing /proc/meminfo fails closed for custom limits, but still allows reset to 0.
        std::fs::remove_file(root.join("proc/meminfo")).unwrap();
        assert!(set_arc_max_at(root, 4 * 1024 * 1024 * 1024).is_err());
        assert!(set_arc_max_at(root, 0).is_ok());
    }
}
