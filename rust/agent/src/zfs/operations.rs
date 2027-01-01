//! Pool listing, creation, import/export and health (port of
//! `zfs/operations.go`).

use super::devices::{
    args2, canonical_dev, disk_in_use, is_kernel_device_node, normalize_vdev_topology,
    validate_pool_name, vdev_label, vdev_minimum_disks, whole_disk_path,
};
use super::types::{
    ImportablePool, Pool, PoolConfig, PoolDevice, PoolExpand, PoolHealth, PoolIOStats, PoolScan,
    ZfsDiskHealth,
};
use super::{args, ZfsClient, WIPEFS_BIN, ZFS_BIN, ZPOOL_BIN};
use crate::invalid;
use crate::zfs::validation::{ZfsError, ZfsResult};
use std::collections::HashMap;
use std::path::Path;

/// The per-pool opt-in for hot-spare auto-activation (FR-STO-13, D4). It lives
/// as a user property on the pool root dataset so it travels with the pool.
/// A pool created by this release gets `on` written at create; a pool that
/// predates it has no property and reads as OFF, so auto-activation is never
/// enabled implicitly on an existing pool.
pub const SPARE_AUTOREPLACE_PROPERTY: &str = "naslos:spare-autoreplace";

/// Interpret the stored `naslos:spare-autoreplace` value. `on`/`true`/`yes`/`1`
/// (case-insensitive) is enabled; absent or anything else is OFF, so a pool
/// that predates this release reads as OFF.
pub fn parse_spare_autoreplace(value: Option<&str>) -> bool {
    matches!(
        value.map(str::trim).map(str::to_ascii_lowercase).as_deref(),
        Some("on") | Some("true") | Some("yes") | Some("1")
    )
}

/// ZFS best-practice dataset options for Talos.
///
/// `acltype` is set to `posix` (the value OpenZFS 2.x stores and reports);
/// `posixacl` is only a `zfs set` input alias, so it would read back as `posix`
/// and is not used here.
pub fn default_options() -> std::collections::HashMap<String, String> {
    [
        ("xattr", "sa"),
        ("compression", "zstd"),
        ("acltype", "posix"),
        ("atime", "off"),
        ("dnodesize", "auto"),
        ("relatime", "on"),
        ("recordsize", "128K"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect()
}

/// Pool-create options. Encryption properties are create-only in ZFS and a
/// `zfs set encryption=…` after `zpool create` always fails, leaving a pool
/// without the requested encryption; they are refused before `wipefs`.
pub fn validate_pool_options(options: &HashMap<String, String>) -> ZfsResult<()> {
    for key in options.keys() {
        if matches!(
            key.as_str(),
            "encryption" | "keyformat" | "keylocation" | "encryptionroot"
        ) {
            return Err(invalid!(
                "{key} is a create-only encryption property; pool creation cannot enable it (create the pool, then create encrypted child datasets)"
            ));
        }
        if matches!(key.as_str(), "volsize" | "volblocksize" | "volmode") {
            return Err(invalid!(
                "{key} is a zvol property and cannot be set on a pool"
            ));
        }
    }
    super::dataset::validate_dataset_options(options)
}

/// The outcome of a pool create. `partial` means `zpool create` succeeded but
/// a follow-up step failed; the pool exists and the repair list names the
/// property that still needs to be applied.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct PoolCreateReport {
    pub created: bool,
    pub partial: bool,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub repair: Vec<String>,
}

/// Parse one `zpool list` fragmentation cell into a percent.
///
/// `zpool list -Hp -o fragmentation` prints the exact numeric percent (`12` or
/// `12.34`); a human-readable run may also print `12%`. `-` (and an empty cell)
/// means ZFS cannot report fragmentation yet, so the caller keeps the field
/// absent instead of inventing a zero (FR-RPT-05).
pub fn parse_fragmentation(value: &str) -> Option<f64> {
    let value = value.trim().trim_end_matches('%').trim();
    if value.is_empty() || value == "-" {
        return None;
    }
    let percent: f64 = value.parse().ok()?;
    if !percent.is_finite() || !(0.0..=100.0).contains(&percent) {
        return None;
    }
    Some(percent)
}

/// The mountpoint an imported dataset must have. The pool root lives at
/// `/var/mnt/<pool>`; every child repeats its path below the pool.
pub fn imported_mountpoint(pool: &str, dataset: &str) -> Option<String> {
    if dataset == pool {
        return Some(format!("/var/mnt/{pool}"));
    }
    let relative = dataset.strip_prefix(&format!("{pool}/"))?;
    if relative.is_empty() {
        return None;
    }
    Some(format!("/var/mnt/{pool}/{relative}"))
}

fn record_pool_failure(report: &mut PoolCreateReport, step: &str, err: String, repair: String) {
    report.partial = true;
    report
        .warnings
        .push(format!("the pool was created but {step} failed: {err}"));
    report.repair.push(repair);
}

impl ZfsClient {
    /// All pools with their member disks and active vdev topology. A pool
    /// whose status cannot be read is still listed, without its disks/topology
    /// (display path only — use `pools_strict` before acting on the result).
    pub async fn pools(&self) -> ZfsResult<Vec<Pool>> {
        let mut pools = self.pool_rows().await?;
        for pool in &mut pools {
            // Parse `zpool status -L` for member disks and the vdev topology so
            // the disk wizard and guided setup can mark/bind them.
            if let Ok((disks, topology)) = self.pool_membership(&pool.name).await {
                pool.disks = if disks.is_empty() { None } else { Some(disks) };
                pool.topology = topology;
            }
        }
        // Fragmentation is a numeric `zpool list` property; it is attached
        // best-effort and stays `None` when ZFS cannot report it (FR-RPT-05).
        let fragmentation = self.pool_fragmentation().await;
        for pool in &mut pools {
            pool.fragmentation_percent = fragmentation.get(&pool.name).copied();
        }
        Ok(pools)
    }

    /// Every pool with its members and topology; fails if any `zpool status`
    /// fails. Used by guards and the guided setup discovery, which must not
    /// act on a pool whose members could not be read.
    pub async fn pools_strict(&self) -> ZfsResult<Vec<Pool>> {
        let mut pools = self.pool_rows().await?;
        for pool in &mut pools {
            let (disks, topology) = self.pool_membership(&pool.name).await?;
            if disks.is_empty() {
                return Err(ZfsError::Other(format!(
                    "pool {:?} has no readable member disks",
                    pool.name
                )));
            }
            pool.disks = Some(disks);
            pool.topology = topology;
        }
        Ok(pools)
    }

    /// Per-pool `fragmentation` from `zpool list -Hp -o name,fragmentation`.
    ///
    /// `-p` prints the exact percent (no `%` and no display rounding), and `-`
    /// means the pool cannot report it yet (for example an empty pool). A read
    /// failure yields an empty map: fragmentation is display/history data and
    /// MUST NOT be synthesized as a zero (FR-RPT-05), so a failed read simply
    /// leaves the field absent.
    async fn pool_fragmentation(&self) -> HashMap<String, f64> {
        let out = match self
            .host_exec(
                ZPOOL_BIN,
                &args(&["list", "-Hp", "-o", "name,fragmentation"]),
            )
            .await
        {
            Ok(out) => out,
            Err(_) => return HashMap::new(),
        };
        let mut map = HashMap::new();
        for line in out.trim().split('\n') {
            let fields: Vec<&str> = line.split('\t').collect();
            if fields.len() < 2 || fields[0].is_empty() {
                continue;
            }
            if let Some(percent) = parse_fragmentation(fields[1]) {
                map.insert(fields[0].to_string(), percent);
            }
        }
        map
    }

    /// `zpool list` rows, without per-pool status.
    async fn pool_rows(&self) -> ZfsResult<Vec<Pool>> {
        let out = match self
            .host_exec(
                ZPOOL_BIN,
                &args(&["list", "-H", "-o", "name,size,alloc,free,health"]),
            )
            .await
        {
            Ok(out) => out,
            Err(e) => return Err(ZfsError::Other(format!("listing pools: {}", e.message))),
        };

        let mut pools = Vec::new();
        for line in out.trim().split('\n') {
            if line.is_empty() {
                continue;
            }
            let fields: Vec<&str> = line.split('\t').collect();
            if fields.len() < 5 {
                continue;
            }
            let pool = Pool {
                name: fields[0].to_string(),
                size: fields[1].to_string(),
                alloc: fields[2].to_string(),
                free: fields[3].to_string(),
                health: fields[4].to_string(),
                ..Default::default()
            };
            pools.push(pool);
        }
        Ok(pools)
    }

    /// Member devices of a pool, parsed from `zpool status -L`.
    ///
    /// `-L` prints the kernel device name (`sdc2`) rather than the stored
    /// partuuid, so a pool imported by partuuid still yields usable `/dev/…`
    /// paths instead of bare GUIDs (which the parser below discards).
    pub async fn pool_disks(&self, name: &str) -> ZfsResult<Vec<String>> {
        Ok(self.pool_membership(name).await?.0)
    }

    /// Member devices and the active vdev topology from one `zpool status -L`
    /// read. The topology uses the same mirror/raidz1-3/single naming as the
    /// importable parser, derived from the config tree.
    async fn pool_membership(&self, name: &str) -> ZfsResult<(Vec<String>, String)> {
        validate_pool_name(name)?;
        let out = match self
            .host_exec(ZPOOL_BIN, &args(&["status", "-L", name]))
            .await
        {
            Ok(out) => out,
            Err(e) => {
                let output = e.output.trim();
                let reason = if output.is_empty() {
                    e.message
                } else {
                    format!("{output} ({})", e.message)
                };
                return Err(ZfsError::Other(format!("zpool status -L {name}: {reason}")));
            }
        };

        let health = parse_pool_health_with_groups(name, &out);
        let mut disks = Vec::new();
        collect_pool_member_disks(&self.host_root, &health.config, name, &mut disks)?;
        Ok((disks, topology_from_health(&health)))
    }

    /// Detailed `zpool status` output.
    pub async fn pool_status(&self, name: &str) -> ZfsResult<String> {
        self.pool_status_with(name, false).await
    }

    /// `zpool status -L`: the config rows name the kernel device (`sdc2`)
    /// instead of the stored GUID/path. Disk membership needs this, because a
    /// pool imported by GUID would otherwise list opaque ids that cannot be
    /// matched to a whole disk.
    async fn pool_status_kernel(&self, name: &str) -> ZfsResult<String> {
        self.pool_status_with(name, true).await
    }

    async fn pool_status_with(&self, name: &str, kernel_names: bool) -> ZfsResult<String> {
        validate_pool_name(name)?;
        let argv = if kernel_names {
            args(&["status", "-L", name])
        } else {
            args2("status", name)
        };
        match self.host_exec(ZPOOL_BIN, &argv).await {
            Ok(out) => Ok(out),
            Err(e) => Err(ZfsError::Other(format!("pool status: {}", e.message))),
        }
    }

    /// Create a pool with best-practice options.
    pub async fn create_pool(&self, cfg: &PoolConfig) -> ZfsResult<PoolCreateReport> {
        validate_pool_name(&cfg.name)?;
        let topology = normalize_vdev_topology(&cfg.topology)?;
        validate_pool_options(&cfg.options)?;
        // Build and validate the exact property set that will be applied after
        // create, before any disk is wiped.
        let mut planned_options = default_options();
        for (key, value) in &cfg.options {
            planned_options.insert(key.clone(), value.trim().to_string());
        }
        if cfg.disks.is_empty() {
            return Err(ZfsError::Validation("at least one disk is required".into()));
        }
        let min = vdev_minimum_disks(&topology);
        if cfg.disks.len() < min {
            return Err(invalid!(
                "creating {} needs at least {} disks, got {}",
                vdev_label(&topology),
                min,
                cfg.disks.len()
            ));
        }

        // Serialize the whole check → wipe → create sequence. Without this the
        // existence check, the ownership snapshot and the wipe race each other.
        let _guard = self.mutation_lock.lock().await;

        // Refuse if the pool already exists.
        if self
            .host_exec(ZPOOL_BIN, &args2("list", &cfg.name))
            .await
            .is_ok()
        {
            return Err(invalid!("pool {:?} already exists", cfg.name));
        }

        // Fail closed: if a pool's status cannot be read we do not know whether
        // its disks are free, so we must not wipe anything.
        let members = self.pool_members_strict().await?;
        let importable = self.importable_members().await?;
        let disks = self.normalize_disk_set_for_host(&cfg.disks, &members)?;
        for dev in &disks {
            if let Some(owner) = importable.get(dev) {
                return Err(invalid!(
                    "disk {} belongs to exported pool {:?}; import or destroy that pool first",
                    dev,
                    owner
                ));
            }
        }

        let mut cache = String::new();
        if !cfg.cache.is_empty() {
            let normalized =
                self.normalize_disk_set_for_host(std::slice::from_ref(&cfg.cache), &members)?;
            cache = normalized[0].clone();
            if let Some(owner) = importable.get(&cache) {
                return Err(invalid!(
                    "cache disk {} belongs to exported pool {:?}; import or destroy that pool first",
                    cache,
                    owner
                ));
            }
            if disks.contains(&cache) {
                return Err(invalid!(
                    "disk {} cannot be both a data disk and the cache device",
                    cache
                ));
            }
        }

        // Agent-side system-disk guard: pool ownership alone does not protect
        // a mounted disk (for example the Talos root/state partitions). The
        // guard runs before wipefs and before `zpool create -f`, because both
        // destroy the disk's existing contents.
        let mut candidates = disks.clone();
        if !cache.is_empty() {
            candidates.push(cache.clone());
        }
        for disk in &candidates {
            if let Some(reason) = disk_in_use(&self.host_root, disk) {
                return Err(crate::conflict!(
                    "refusing to create a pool on {disk}: {reason}"
                ));
            }
        }

        // Wipe signatures when wipefs exists; Talos's ZFS extension may not ship it.
        // The cache disk is wiped alongside the data disks (after the
        // `disk_in_use` guard above) so `zpool add -f ... cache` cannot reuse
        // stale labels.
        if self.host_bin_exists(WIPEFS_BIN) {
            for disk in &candidates {
                if let Err(e) = self.host_exec(WIPEFS_BIN, &args(&["--all", disk])).await {
                    return Err(ZfsError::Other(format!("wiping {}: {}", disk, e.message)));
                }
            }
        }

        let mut argv: Vec<String> = args(&["create", "-f", "-o", "ashift=12"]);
        argv.push(cfg.name.clone());
        match topology.as_str() {
            "mirror" => {
                argv.push("mirror".into());
                argv.extend(disks.clone());
            }
            "raidz1" | "raidz" | "raidz2" | "raidz3" => {
                argv.push(topology.clone());
                argv.extend(disks.clone());
            }
            _ => {
                argv.extend(disks.clone());
            }
        }

        if let Err(e) = self.host_exec(ZPOOL_BIN, &argv).await {
            // `zpool create` may "fail" with a mount error on Talos even though
            // the pool was created; verify rather than trusting the exit code.
            if self
                .host_exec(ZPOOL_BIN, &args2("list", &cfg.name))
                .await
                .is_err()
            {
                return Err(ZfsError::Other(format!(
                    "creating pool: {}: {}",
                    e.output, e.message
                )));
            }
        }

        // Writable mountpoint (Talos root is read-only).
        let mut report = PoolCreateReport {
            created: true,
            ..Default::default()
        };
        let mountpoint = format!("/var/mnt/{}", cfg.name);
        let mp_arg = format!("mountpoint={mountpoint}");
        if let Err(e) = self
            .host_exec(ZFS_BIN, &args(&["set", &mp_arg, &cfg.name]))
            .await
        {
            record_pool_failure(
                &mut report,
                "setting its mountpoint",
                format!("{}: {}", e.output.trim(), e.message),
                format!("zfs set {mp_arg} {}", cfg.name),
            );
        }

        // Apply dataset options (defaults merged with the request), sorted so the
        // command sequence is deterministic.
        let mut keys: Vec<&String> = planned_options.keys().collect();
        keys.sort();
        for k in keys {
            if k == "mountpoint" {
                continue;
            }
            let set_arg = format!("{}={}", k, planned_options[k]);
            if let Err(e) = self
                .host_exec(ZFS_BIN, &args(&["set", &set_arg, &cfg.name]))
                .await
            {
                record_pool_failure(
                    &mut report,
                    &format!("setting {k}"),
                    format!("{}: {}", e.output.trim(), e.message),
                    format!("zfs set {set_arg} {}", cfg.name),
                );
            }
        }

        // Disable SELinux contexts (required for Talos).
        if let Err(e) = self
            .host_exec(
                ZFS_BIN,
                &args(&[
                    "set",
                    "context=none",
                    "fscontext=none",
                    "defcontext=none",
                    "rootcontext=none",
                    &cfg.name,
                ]),
            )
            .await
        {
            record_pool_failure(
                &mut report,
                "disabling SELinux contexts",
                format!("{}: {}", e.output.trim(), e.message),
                format!(
                    "zfs set context=none fscontext=none defcontext=none rootcontext=none {}",
                    cfg.name
                ),
            );
        }

        // New pools default to spare auto-activation ON (FR-STO-13, D4). The
        // property travels with the pool; an existing pool that predates this
        // release has no property and therefore stays OFF until an admin opts
        // in.
        let spare_setting = format!("{SPARE_AUTOREPLACE_PROPERTY}=on");
        if let Err(e) = self
            .host_exec(ZFS_BIN, &args(&["set", &spare_setting, &cfg.name]))
            .await
        {
            record_pool_failure(
                &mut report,
                "enabling spare auto-replace",
                format!("{}: {}", e.output.trim(), e.message),
                format!("zfs set {spare_setting} {}", cfg.name),
            );
        }

        if !cache.is_empty() {
            if let Err(e) = self
                .host_exec(ZPOOL_BIN, &args(&["add", "-f", &cfg.name, "cache", &cache]))
                .await
            {
                record_pool_failure(
                    &mut report,
                    &format!("adding cache device {cache}"),
                    format!("{}: {}", e.output.trim(), e.message),
                    format!("zpool add -f {} cache {cache}", cfg.name),
                );
            }
        }

        Ok(report)
    }

    /// Destroy a pool.
    ///
    /// A pool whose datasets are mounted or held open fails with `pool is
    /// busy`; the caller must stop its consumers first. Do not force-unmount
    /// datasets here: that takes shares offline and is not atomic if the
    /// destroy still fails.
    pub async fn destroy_pool(&self, name: &str, force: bool) -> ZfsResult<()> {
        validate_pool_name(name)?;
        let mut argv = vec!["destroy"];
        if force {
            argv.push("-f");
        }
        argv.push(name);
        match self.host_exec(ZPOOL_BIN, &args(&argv)).await {
            Ok(_) => Ok(()),
            Err(e) => Err(ZfsError::Other(format!(
                "destroying pool: {}: {}",
                e.output.trim(),
                e.message
            ))),
        }
    }

    /// Read the `naslos:spare-autoreplace` user property off the pool root
    /// dataset (FR-STO-13). Returns `None` when the property is absent (an
    /// existing pool created before this release reads as OFF), and the raw
    /// stored string otherwise. `zfs get -H -o value` prints `-` for an unset
    /// user property on some versions, so that is normalized to `None` too.
    pub async fn spare_autoreplace_property(&self, pool: &str) -> ZfsResult<Option<String>> {
        validate_pool_name(pool)?;
        let out = self
            .host_exec(
                ZFS_BIN,
                &args(&["get", "-H", "-o", "value", SPARE_AUTOREPLACE_PROPERTY, pool]),
            )
            .await
            .map_err(|e| {
                ZfsError::Other(format!(
                    "reading {SPARE_AUTOREPLACE_PROPERTY} on {pool}: {}: {}",
                    e.output.trim(),
                    e.message
                ))
            })?;
        let value = out.trim();
        if value.is_empty() || value == "-" || value.eq_ignore_ascii_case("none") {
            Ok(None)
        } else {
            Ok(Some(value.to_string()))
        }
    }

    /// Persist `naslos:spare-autoreplace=<on|off>` on the pool root dataset
    /// (FR-STO-13). Only `on`/`off` are accepted; anything else is refused
    /// before it reaches `zfs set`.
    pub async fn set_spare_autoreplace_property(&self, pool: &str, enabled: bool) -> ZfsResult<()> {
        validate_pool_name(pool)?;
        let value = if enabled { "on" } else { "off" };
        let setting = format!("{SPARE_AUTOREPLACE_PROPERTY}={value}");
        self.host_exec(ZFS_BIN, &args(&["set", &setting, pool]))
            .await
            .map_err(|e| {
                ZfsError::Other(format!(
                    "setting {setting} on {pool}: {}: {}",
                    e.output.trim(),
                    e.message
                ))
            })?;
        Ok(())
    }

    /// Pools that can be imported but are not active (`zpool import` dry run).
    ///
    /// Each pool block's `config:` tree has the same depth rules as `zpool
    /// status` (OpenZFS prints the pool row, top-level vdevs and members at
    /// increasing indentation). Topology comes from [`topology_from_health`]
    /// and members from the same tree, so auxiliary `logs`/`special`/`cache`/
    /// `spares`/`dedup` rows contribute member disks but never topology.
    pub async fn list_importable(&self) -> ZfsResult<Vec<ImportablePool>> {
        let out = match self.host_exec(ZPOOL_BIN, &args(&["import"])).await {
            Ok(out) => out,
            Err(e) => {
                // `zpool import` exits non-zero with "no pools available to
                // import" on a clean node; that is not a failure.
                let combined = format!("{} {}", e.output, e.message);
                if combined.to_ascii_lowercase().contains("no pools available") {
                    return Ok(Vec::new());
                }
                return Err(ZfsError::Other(format!(
                    "listing importable pools: {}",
                    combined.trim()
                )));
            }
        };

        let mut pools: Vec<ImportablePool> = Vec::new();
        let mut cur_name: Option<String> = None;
        let mut block = String::new();
        for line in out.lines() {
            if let Some(rest) = line.trim().strip_prefix("pool:") {
                if let Some(name) = cur_name.take() {
                    pools.push(parse_importable_block(&self.host_root, &name, &block)?);
                }
                block.clear();
                block.push_str(line);
                block.push('\n');
                cur_name = Some(rest.trim().to_string());
            } else if cur_name.is_some() {
                block.push_str(line);
                block.push('\n');
            }
        }
        if let Some(name) = cur_name.take() {
            pools.push(parse_importable_block(&self.host_root, &name, &block)?);
        }
        Ok(pools)
    }

    /// Import an existing pool, or every available pool when `name` is empty.
    ///
    /// Import never mounts (`-N`): the stored mountpoints are enumerated,
    /// remapped to `/var/mnt/<pool>/…`, and only then mounted deliberately.
    /// `-f` is refused unless the caller explicitly confirmed it; an automatic
    /// force-import could take over a pool another node still serves.
    pub async fn import_pool(&self, name: &str, force: bool) -> ZfsResult<()> {
        if !name.is_empty() {
            validate_pool_name(name)?;
        }
        let before: std::collections::HashSet<String> = self
            .pool_rows()
            .await?
            .into_iter()
            .map(|p| p.name)
            .collect();

        let mut argv: Vec<String> = args(&["import", "-N"]);
        if force {
            argv.push("-f".into());
        }
        if !name.is_empty() {
            argv.push(name.to_string());
        }
        if let Err(e) = self.host_exec(ZPOOL_BIN, &argv).await {
            return Err(ZfsError::Other(format!(
                "importing pool: {}: {}",
                e.output, e.message
            )));
        }

        let imported: Vec<String> = self
            .pool_rows()
            .await?
            .into_iter()
            .map(|p| p.name)
            .filter(|pool| !before.contains(pool))
            .collect();
        for pool in imported {
            // A mountpoint failure must not fail the import: the pool exists
            // and serving it deliberately is the next step.
            if let Err(e) = self.reconcile_import_mountpoints(&pool).await {
                tracing::warn!("imported pool {} but could not mount it safely: {e}", pool);
            }
        }
        Ok(())
    }

    /// Enumerate a newly imported pool's stored mountpoints, remap anything
    /// outside `/var/mnt/<pool>`, then mount each dataset deliberately.
    async fn reconcile_import_mountpoints(&self, pool: &str) -> ZfsResult<()> {
        let out = match self
            .host_exec(
                ZFS_BIN,
                &args(&["list", "-H", "-o", "name,mountpoint,canmount", "-r", pool]),
            )
            .await
        {
            Ok(out) => out,
            Err(e) => {
                return Err(ZfsError::Other(format!(
                    "listing mountpoints of imported pool {pool}: {}: {}",
                    e.output.trim(),
                    e.message
                )))
            }
        };
        for line in out.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let fields: Vec<&str> = line.split('\t').collect();
            if fields.len() < 3 {
                continue;
            }
            let (dataset, mountpoint, canmount) = (fields[0], fields[1], fields[2]);
            let Some(expected) = imported_mountpoint(pool, dataset) else {
                return Err(crate::invalid!(
                    "imported dataset {dataset:?} is outside pool {pool}; refusing to mount it"
                ));
            };
            if mountpoint != expected {
                let prop = format!("mountpoint={expected}");
                if let Err(e) = self
                    .host_exec(ZFS_BIN, &args(&["set", &prop, dataset]))
                    .await
                {
                    return Err(ZfsError::Other(format!(
                        "remapping {dataset} from {mountpoint:?} to {expected}: {}: {}",
                        e.output.trim(),
                        e.message
                    )));
                }
                tracing::warn!(
                    "remapped imported dataset {} mountpoint {:?} -> {:?}",
                    dataset,
                    mountpoint,
                    expected
                );
            }
            if canmount == "off" {
                continue;
            }
            match self.host_exec(ZFS_BIN, &args(&["mount", dataset])).await {
                Ok(_) => {}
                Err(e) => {
                    let lower = e.output.to_ascii_lowercase();
                    if !lower.contains("already mounted")
                        && !lower.contains("filesystem is already mounted")
                    {
                        tracing::warn!(
                            "imported dataset {} was not mounted at {}: {}",
                            dataset,
                            expected,
                            e.output.trim()
                        );
                    }
                }
            }
        }
        Ok(())
    }

    /// Export a pool.
    pub async fn export_pool(&self, name: &str) -> ZfsResult<()> {
        validate_pool_name(name)?;
        match self.host_exec(ZPOOL_BIN, &args(&["export", name])).await {
            Ok(_) => Ok(()),
            Err(e) => Err(ZfsError::Other(format!(
                "exporting pool: {}: {}",
                e.output, e.message
            ))),
        }
    }

    /// Structured health from `zpool status` plus `zpool iostat`.
    pub async fn pool_health(&self, name: &str) -> ZfsResult<PoolHealth> {
        let out = self.pool_status(name).await?;

        let mut health = parse_pool_health(name, &out);

        if let Ok(io_out) = self
            .host_exec(ZPOOL_BIN, &args(&["iostat", "-v", name, "1", "1"]))
            .await
        {
            health.io_stats = parse_io_stats(&io_out, name);
        }

        Ok(health)
    }

    /// Start a scrub (`zpool scrub <pool>`). Whether a scrub is already running
    /// is decided by the API from `pool_health().scan`; the agent only runs the
    /// validated, argument-free command.
    pub async fn scrub_pool(&self, name: &str) -> ZfsResult<()> {
        validate_pool_name(name)?;
        match self.host_exec(ZPOOL_BIN, &args(&["scrub", name])).await {
            Ok(_) => Ok(()),
            Err(e) => Err(ZfsError::Other(format!(
                "starting scrub on {name}: {}: {}",
                e.output, e.message
            ))),
        }
    }

    /// Per-disk ZFS membership and error counters, keyed by canonical
    /// `/dev/<node>`. Best effort: a pool whose status cannot be read is
    /// skipped, because the SMART half of the health page must still work.
    pub async fn disk_health(&self) -> HashMap<String, ZfsDiskHealth> {
        let pools = match self.pool_rows().await {
            Ok(pools) => pools,
            Err(e) => {
                tracing::warn!("disk health: listing pools: {e}");
                return HashMap::new();
            }
        };

        let mut map = HashMap::new();
        for pool in pools {
            let Ok(out) = self.pool_status_kernel(&pool.name).await else {
                continue;
            };
            // Group rows are needed to label a cache/log member, but they must
            // not appear in the pool page's `PoolHealth.config`.
            let health = parse_pool_health_with_groups(&pool.name, &out);
            for dev in &health.config {
                self.collect_disk_health(&pool.name, dev, None, &mut map);
            }
        }
        map
    }

    fn collect_disk_health(
        &self,
        pool: &str,
        dev: &PoolDevice,
        parent: Option<&str>,
        map: &mut HashMap<String, ZfsDiskHealth>,
    ) {
        if let Some(children) = &dev.devices {
            // The first level is the pool row itself; its children are the
            // real vdevs (mirror-0, raidz1-0, …). Do not label every leaf with
            // the pool name.
            let child_parent = if dev.name == pool {
                parent
            } else {
                Some(dev.name.as_str())
            };
            for child in children {
                self.collect_disk_health(pool, child, child_parent, map);
            }
            return;
        }

        let Some(device) = canonical_zfs_device(&self.host_root, &dev.name) else {
            return;
        };
        // A pool member is normally a partition (`sdc2`, `nvme0n1p1`), but the
        // health page lists whole disks. Attribute the member to the disk that
        // carries the ZFS label instead of dropping it.
        let device = whole_disk_path(&device).unwrap_or(device);
        let member = ZfsDiskHealth {
            pool: pool.to_string(),
            vdev: parent.unwrap_or(&dev.name).to_string(),
            state: dev.state.clone(),
            read_errors: parse_count(&dev.read),
            write_errors: parse_count(&dev.write),
            cksum_errors: parse_count(&dev.cksum),
        };
        match map.get_mut(&device) {
            Some(existing) => merge_disk_health(existing, member),
            None => {
                map.insert(device, member);
            }
        }
    }
}

/// Merge two members that live on the same physical disk (for example a data
/// partition plus a log or cache partition). The worse state wins, the error
/// counters add up, and the vdev labels are kept so neither member disappears.
fn merge_disk_health(existing: &mut ZfsDiskHealth, incoming: ZfsDiskHealth) {
    if state_severity(&incoming.state) > state_severity(&existing.state) {
        existing.pool = incoming.pool.clone();
        existing.state = incoming.state.clone();
        existing.vdev = merge_labels(&incoming.vdev, &existing.vdev);
    } else {
        existing.vdev = merge_labels(&existing.vdev, &incoming.vdev);
    }
    existing.read_errors = existing.read_errors.saturating_add(incoming.read_errors);
    existing.write_errors = existing.write_errors.saturating_add(incoming.write_errors);
    existing.cksum_errors = existing.cksum_errors.saturating_add(incoming.cksum_errors);
}

fn merge_labels(first: &str, second: &str) -> String {
    let mut labels: Vec<&str> = first.split(", ").collect();
    if !labels.contains(&second) {
        labels.push(second);
    }
    labels.join(", ")
}

/// Higher is worse. Unknown/empty states rank below ONLINE so a real state
/// always wins a merge.
fn state_severity(state: &str) -> u8 {
    match state.to_ascii_uppercase().as_str() {
        "FAULTED" | "REMOVED" => 6,
        "UNAVAIL" => 5,
        "OFFLINE" => 4,
        "DEGRADED" => 3,
        "ONLINE" => 2,
        _ => 1,
    }
}

/// Parse the fields of `zpool status` (everything before the I/O stats).
///
/// The auxiliary group rows (`spares`, `special`, `cache`, `logs`, `dedup`)
/// are split out of `config`: the pool page's data-vdev tree must stay free of
/// them, while `special` and the `spares` members are exposed as their own
/// fields (FR-STO-13/14).
pub fn parse_pool_health(name: &str, out: &str) -> PoolHealth {
    let mut health = parse_pool_health_with(name, out, true);
    split_vdev_groups(&mut health);
    health
}

/// Parse with the auxiliary groups left in `config`, for the disk-health map
/// that attributes a cache/log member to its group, and for the topology
/// operations that read the raw tree.
pub fn parse_pool_health_with_groups(name: &str, out: &str) -> PoolHealth {
    parse_pool_health_with(name, out, true)
}

/// Split the auxiliary group rows (`spares`, `special`, `cache`, `logs`,
/// `dedup`) out of `config` into the dedicated fields.
///
/// `config` is the pool page's data-vdev tree and must not contain group rows,
/// but the page needs to know whether a `special` vdev and which spares exist
/// (to disable "Add Special Vdev" and to offer spare removal).
fn split_vdev_groups(health: &mut PoolHealth) {
    let mut kept = Vec::with_capacity(health.config.len());
    for (index, dev) in health.config.drain(..).enumerate() {
        // `config[0]` is always the pool row (the `zpool status` contract), and
        // it keeps its name. Identify it by POSITION, not name: a pool may be
        // named `log`/`logs`/`spares`/`special`/… (all valid pool names), and
        // such a pool with a real matching group prints TWO rows with that
        // name. Skipping by name would fold the real group row into `kept` and
        // hide it, and classifying the pool row by name would move its data
        // vdevs into the group field and let `zpool remove` target a data disk.
        if index == 0 {
            kept.push(dev);
            continue;
        }
        if dev.name.eq_ignore_ascii_case("spares") || dev.name.eq_ignore_ascii_case("spare") {
            health.spares.extend(dev.devices.unwrap_or_default());
        } else if dev.name.eq_ignore_ascii_case("special") {
            health.special = Some(dev);
        } else if dev.name.eq_ignore_ascii_case("logs") || dev.name.eq_ignore_ascii_case("log") {
            // The separate log (SLOG) group is exposed as its own field so the
            // pool page can show and remove it (FR-STO-15). Its members (a
            // plain disk or a mirror) do not render inside the data tree.
            health.logs.extend(dev.devices.unwrap_or_default());
        } else if dev.name.eq_ignore_ascii_case("cache") {
            // Cache (L2ARC) is not a data vdev: losing it loses no data, and it
            // must never appear in the data tree or be offered as a replace or
            // mirror target (FR-STO-16).
            health.caches.extend(dev.devices.unwrap_or_default());
        } else if dev.name.eq_ignore_ascii_case("dedup") {
            // Dedup vdevs are likewise not data vdevs (FR-STO-16).
            health.dedup.extend(dev.devices.unwrap_or_default());
        } else if is_vdev_group(&dev.name) {
            // A leftover group name (none today beyond the ones above) is
            // folded into the pool row so nothing silently disappears.
            if let Some(pool_row) = kept.first_mut() {
                pool_row
                    .devices
                    .get_or_insert_with(Vec::new)
                    .extend(dev.devices.unwrap_or_default());
            }
        } else {
            kept.push(dev);
        }
    }
    health.config = kept;
}

/// Like [`parse_pool_health`], but optionally keeps the non-leaf group rows
/// (`cache`, `logs`, `spares`, `special`, `dedup`) so disk membership can
/// attribute a member to its group instead of the pool row.
fn parse_pool_health_with(name: &str, out: &str, keep_groups: bool) -> PoolHealth {
    let mut health = PoolHealth {
        name: name.to_string(),
        ..Default::default()
    };
    let mut in_config = false;
    let mut header_seen = false;
    let mut entries: Vec<(usize, PoolDevice)> = Vec::new();

    for line in out.split('\n') {
        let trimmed = line.trim();

        if !in_config {
            if let Some(idx) = trimmed.find(':') {
                if idx > 0 {
                    let key = trimmed[..idx].trim();
                    let val = trimmed[idx + 1..].trim();
                    match key {
                        "pool" => health.name = val.to_string(),
                        "state" => health.state = val.to_string(),
                        "scan" => health.scan = val.to_string(),
                        "errors" => health.errors = val.to_string(),
                        _ => {}
                    }
                }
            }
            if trimmed == "config:" {
                in_config = true;
                header_seen = false;
            }
            continue;
        }

        if trimmed.is_empty() {
            if header_seen {
                in_config = false;
            }
            continue;
        }
        if !header_seen {
            let fields: Vec<&str> = trimmed.split_whitespace().collect();
            header_seen = true;
            // `zpool status` prints a `NAME STATE READ WRITE CKSUM` header;
            // `zpool import` prints no header and starts directly with the
            // pool row. Skip only the real header, never the pool row.
            if fields.first().copied() == Some("NAME") && fields.get(1).copied() == Some("STATE") {
                continue;
            }
        }
        let fields: Vec<&str> = trimmed.split_whitespace().collect();
        if fields.len() < 5 {
            // Group rows (`cache`, `logs`, `spares`, `special`, `dedup`) have no
            // counters. Disk membership keeps them so its members are
            // attributed to the group vdev; the pool page does not.
            if !keep_groups {
                continue;
            }
            let indent = line.len() - line.trim_start().len();
            if fields.len() == 1 && is_vdev_group(fields[0]) {
                entries.push((
                    indent,
                    PoolDevice {
                        name: fields[0].to_string(),
                        ..Default::default()
                    },
                ));
            } else if fields.len() == 1 {
                // `zpool import` prints cache/spare members as a single token
                // with no state/state counters.
                entries.push((
                    indent,
                    PoolDevice {
                        name: fields[0].to_string(),
                        ..Default::default()
                    },
                ));
            } else if fields.len() >= 2 {
                // A spare member is `sdf AVAIL` (or `INUSE`); a counter-less
                // auxiliary member has only its name and state.
                entries.push((
                    indent,
                    PoolDevice {
                        name: fields[0].to_string(),
                        state: fields[1].to_string(),
                        read: fields.get(2).copied().unwrap_or("0").to_string(),
                        write: fields.get(3).copied().unwrap_or("0").to_string(),
                        cksum: fields.get(4).copied().unwrap_or("0").to_string(),
                        devices: None,
                    },
                ));
            }
            continue;
        }
        let dev = PoolDevice {
            name: fields[0].to_string(),
            state: fields[1].to_string(),
            read: fields[2].to_string(),
            write: fields[3].to_string(),
            cksum: fields[4].to_string(),
            devices: None,
        };
        entries.push((line.len() - line.trim_start().len(), dev));
    }

    let mut index = 0;
    health.config = build_device_tree(&entries, &mut index, 0);
    health.expand = parse_expand(out);
    // The scan line is captured above for display; also parse its progress so
    // the pool page can show a scrub/resilver percentage (FR-STO-16).
    health.scan_status = parse_scan(out);
    health
}

/// Parse the `scan:` block of `zpool status`, including its indented
/// continuation line for an in-progress scrub or resilver (FR-STO-16).
///
/// Returns `None` when the pool printed no scan line, or when the line does
/// not describe a scrub/resilver (for example `scrub canceled`, which carries
/// no progress).
pub fn parse_scan(out: &str) -> Option<PoolScan> {
    let mut lines = out.lines();
    let mut block: Vec<&str> = Vec::new();
    for line in lines.by_ref() {
        let Some(rest) = line.trim().strip_prefix("scan:") else {
            continue;
        };
        block.push(rest.trim());
        // An in-progress scan wraps onto indented continuation lines; a
        // finished scan is a single line.
        for cont in lines.by_ref() {
            let trimmed = cont.trim();
            if trimmed.is_empty() || (!cont.starts_with(' ') && !cont.starts_with('\t')) {
                break;
            }
            block.push(trimmed);
        }
        break;
    }
    if block.is_empty() {
        return None;
    }
    let joined = block.join(" ");
    parse_scan_block(&joined)
}

/// Parse the joined text of one `scan:` block into a [`PoolScan`].
///
/// Only a running or finished scrub/resilver is reported. `canceled`,
/// `paused` and `none requested` describe no usable progress (and a canceled
/// scrub did not complete), so they return `None` instead of a misleading
/// "completed" state.
fn parse_scan_block(text: &str) -> Option<PoolScan> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let first = words.first().copied().unwrap_or("");
    // A finished resilver (from a replace/attach) prints `resilvered …`, while
    // an in-progress one prints `resilver in progress …`; normalize both to
    // `resilver` so the completed case is reported, not dropped.
    let (function, finished_word) = match first {
        "resilvered" => ("resilver".to_string(), true),
        "scrub" | "resilver" => (first.to_string(), false),
        _ => return None,
    };
    let in_progress = text.contains(" in progress");
    let completed = finished_word || text.contains(" repaired ") || text.contains(" finished ");
    let canceled = text.contains(" canceled ") || text.contains(" paused ");
    if canceled || (!in_progress && !completed) {
        return None;
    }
    let state = if in_progress {
        "in progress"
    } else {
        "completed"
    };
    let percent = words
        .iter()
        .find_map(|w| w.strip_suffix('%'))
        .filter(|p| p.chars().any(|c| c.is_ascii_digit()))
        .unwrap_or("")
        .to_string();
    let rate = words
        .iter()
        .find(|w| w.trim_end_matches(',').ends_with("/s"))
        .map(|w| w.trim_end_matches(',').to_string())
        .unwrap_or_default();
    let remaining = words
        .iter()
        .position(|w| *w == "done,")
        .map(|i| {
            let rest = &words[i + 1..];
            let end = rest.iter().position(|w| *w == "to").unwrap_or(rest.len());
            rest[..end].join(" ")
        })
        .unwrap_or_default();

    Some(PoolScan {
        function,
        state: state.to_string(),
        in_progress,
        percent,
        rate,
        remaining,
        detail: text.to_string(),
    })
}

/// Parse the `expand:` block of `zpool status` (OpenZFS RAIDZ expansion).
///
/// The block starts at a top-level `expand:` line and continues on indented
/// lines until the next top-level section (`config:`, `errors:`). Both forms
/// are recognised:
///
/// ```text
/// expand: expansion of raidz2-0 in progress since Sun Nov  17  18:48:14  2024
///         1.48T / 17.9T copied at 171M/s, 8.30% done, 1 days 03:56:00 to go
/// expand: expanded raidz1-1 copied 10.8T in 17:02:49, on Sat Apr 26 13:27:08 2025
/// ```
pub fn parse_expand(out: &str) -> Option<PoolExpand> {
    let mut lines = out.lines();
    let mut block: Vec<&str> = Vec::new();
    for line in lines.by_ref() {
        let Some(rest) = line.trim().strip_prefix("expand:") else {
            continue;
        };
        block.push(rest.trim());
        for cont in lines.by_ref() {
            let trimmed = cont.trim();
            if trimmed.is_empty() || (!cont.starts_with(' ') && !cont.starts_with('\t')) {
                break;
            }
            block.push(trimmed);
        }
        break;
    }
    if block.is_empty() {
        return None;
    }
    Some(parse_expand_block(&block.join(" ")))
}

/// Parse the joined text of one `expand:` block.
fn parse_expand_block(text: &str) -> PoolExpand {
    let words: Vec<&str> = text.split_whitespace().collect();
    let in_progress = text.contains(" in progress");
    let state = if in_progress {
        "in progress"
    } else if text.starts_with("expanded") {
        "completed"
    } else {
        ""
    };

    // `expansion of raidz2-0 in progress` / `expanded raidz1-1 copied`.
    let vdev = if let Some(rest) = text.strip_prefix("expansion of ") {
        rest.split_whitespace().next().unwrap_or("").to_string()
    } else if let Some(rest) = text.strip_prefix("expanded ") {
        rest.split_whitespace().next().unwrap_or("").to_string()
    } else {
        String::new()
    };

    // `1.48T / 17.9T copied` — the token before a bare `/` is the copied
    // amount, the token after it the size being reflowed.
    let mut copied = String::new();
    let mut total = String::new();
    if let Some(i) = words.iter().position(|w| *w == "/") {
        if i > 0 {
            copied = words[i - 1].to_string();
        }
        if let Some(next) = words.get(i + 1) {
            total = next.to_string();
        }
    }
    // Completed form: `expanded raidz1-1 copied 10.8T in 17:02:49`.
    if copied.is_empty() {
        if let Some(i) = words.iter().position(|w| *w == "copied") {
            if let Some(next) = words.get(i + 1) {
                if *next != "in" {
                    copied = next.to_string();
                }
            }
        }
    }

    let percent = words
        .iter()
        .find_map(|w| w.strip_suffix('%'))
        .filter(|p| p.chars().any(|c| c.is_ascii_digit()))
        .unwrap_or("")
        .to_string();
    let rate = words
        .iter()
        .find(|w| w.trim_end_matches(',').ends_with("/s"))
        .map(|w| w.trim_end_matches(',').to_string())
        .unwrap_or_default();
    let remaining = words
        .iter()
        .position(|w| *w == "done,")
        .map(|i| {
            let rest = &words[i + 1..];
            let end = rest.iter().position(|w| *w == "to").unwrap_or(rest.len());
            rest[..end].join(" ")
        })
        .unwrap_or_default();

    PoolExpand {
        vdev,
        state: state.to_string(),
        in_progress,
        copied,
        total,
        percent,
        rate,
        remaining,
        detail: text.to_string(),
    }
}

/// Rebuild the indented `zpool status` config rows into the device tree. The
/// previous one-level parser attached every deeper row to the pool row, which
/// made a mirror/raidz leaf impossible to attribute to its vdev.
fn build_device_tree(
    entries: &[(usize, PoolDevice)],
    index: &mut usize,
    parent_indent: usize,
) -> Vec<PoolDevice> {
    let mut devices = Vec::new();
    while *index < entries.len() {
        let (indent, entry) = &entries[*index];
        if *indent <= parent_indent {
            break;
        }
        let mut dev = entry.clone();
        *index += 1;
        let children = build_device_tree(entries, index, *indent);
        dev.devices = if children.is_empty() {
            None
        } else {
            Some(children)
        };
        devices.push(dev);
    }
    devices
}

fn canonical_zfs_device(host_root: &Path, name: &str) -> Option<String> {
    resolve_member_device(host_root, name).ok().flatten()
}

/// Whether a kernel device name is a zvol node (`zd0`, `zd16`). Zvols are
/// block devices but not selectable whole disks.
fn is_zvol_device(name: &str) -> bool {
    name.strip_prefix("zd")
        .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
}

/// Whether a config-tree leaf is a synthetic vdev label rather than a device
/// path (OpenZFS dRAID distributed spare `draid<P>-<V>-<S>`, or the
/// `indirect-N`/`removing-N`/`replacing-N`/`spare-N` synthetic rows).
fn is_synthetic_vdev_label(name: &str) -> bool {
    if let Some(rest) = name.strip_prefix("draid") {
        let parts: Vec<&str> = rest.split('-').collect();
        if parts.len() == 3
            && parts
                .iter()
                .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
        {
            return true;
        }
    }
    ["indirect-", "removing-", "replacing-", "spare-"]
        .iter()
        .any(|prefix| {
            name.strip_prefix(prefix)
                .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
        })
}

/// Resolve one config-tree leaf name to a kernel device under `/dev`.
///
/// The rules are deliberately one ordered algorithm:
///
/// 1. Probe first. An absolute `/dev/...` name is canonicalised directly.
///    Every other non-empty slash-free name other than `.` or `..` —
///    **including all-digit names, `zd0`-shaped names, kernel-shaped names
///    like `sda` or `nvme-eui.x`, and vdev-group/synthetic-looking names** —
///    is probed against every one-level `/dev/disk/<scheme>/<name>` under
///    host_root, `/dev/mapper/<name>` and `/dev/<name>`. Names containing
///    `/`, or equal to `.` or `..`, are never joined onto scheme directories
///    (a slash-free single component such as `data..backup` is still probed).
///    Each candidate goes through `canonical_dev` (it must stay under host
///    `/dev`) and is kept only when it lands on a strict kernel device node
///    (`is_kernel_device_node`).
/// 2. All distinct canonical devices are compared literally: more than one
///    fails closed with `ambiguous pool member alias`. A partition alias and
///    a whole-disk alias for the same disk are therefore deliberately
///    ambiguous (safe, never a silent pick).
/// 3. Exactly one distinct device is returned.
/// 4. If nothing resolved, a slash-free strict-grammar kernel name (or
///    `/dev/<kernel>`) falls back to `/dev/<kernel>` so hermetic hosts
///    without a `/dev` tree still work.
/// 5. Only after all of the above, an unresolved leaf returns `Ok(None)` when
///    it is a bare (slash-free) numeric GUID, a zvol (`zdN`, `/dev/zdN`,
///    `/dev/zvol/...`), a relative dataset row (contains `/`, does not start
///    with `/`, has no `..` component), a vdev-group name (`logs`/`cache`/
///    `spares`/`spare`/`special`/`dedup`) or a synthetic vdev label (dRAID
///    distributed spare `draid<P>-<V>-<S>` and `indirect-`/`removing-`/
///    `replacing-`/`spare-N`).
/// 6. Everything else — including empty names, `.`/`..` traversal names and
///    absolute non-`/dev` paths such as `/etc/passwd` or `/dev/<digits>` —
///    fails closed with `cannot resolve pool member`.
fn resolve_member_device(host_root: &Path, raw: &str) -> ZfsResult<Option<String>> {
    let name = raw.trim();
    let mut candidates: Vec<String> = Vec::new();
    if name.starts_with("/dev/") {
        candidates.push(name.to_string());
    } else if !name.is_empty()
        && !name.starts_with('/')
        && !name.contains('/')
        && name != "."
        && name != ".."
    {
        if let Ok(entries) = std::fs::read_dir(host_root.join("dev/disk")) {
            let mut schemes: Vec<String> = entries
                .flatten()
                .filter(|entry| entry.path().is_dir())
                .filter_map(|entry| entry.file_name().into_string().ok())
                .collect();
            schemes.sort();
            for scheme in schemes {
                candidates.push(format!("/dev/disk/{scheme}/{name}"));
            }
        }
        candidates.push(format!("/dev/mapper/{name}"));
        candidates.push(format!("/dev/{name}"));
    }
    let mut resolved: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for candidate in &candidates {
        if let Ok(canonical) = canonical_dev(host_root, candidate) {
            if let Some(bare) = canonical.strip_prefix("/dev/") {
                if is_kernel_device_node(bare) {
                    resolved.insert(canonical);
                }
            }
        }
    }
    if resolved.len() > 1 {
        let devices: Vec<&str> = resolved.iter().map(String::as_str).collect();
        return Err(ZfsError::Other(format!(
            "ambiguous pool member alias {raw:?}: resolves to multiple devices ({})",
            devices.join(", ")
        )));
    }
    if let Some(path) = resolved.into_iter().next() {
        return Ok(Some(path));
    }
    let bare_name = name.strip_prefix("/dev/").unwrap_or(name);
    if !bare_name.contains('/') && is_kernel_device_node(bare_name) {
        return Ok(Some(format!("/dev/{bare_name}")));
    }
    if !name.contains('/') && !bare_name.is_empty() && bare_name.chars().all(|c| c.is_ascii_digit())
    {
        return Ok(None);
    }
    if is_zvol_device(bare_name) || name.starts_with("/dev/zvol/") {
        return Ok(None);
    }
    let is_relative_dataset_row = name.contains('/')
        && !name.starts_with('/')
        && !name.split('/').any(|component| component == "..");
    if is_relative_dataset_row {
        return Ok(None);
    }
    if is_vdev_group(name) || is_synthetic_vdev_label(name) {
        return Ok(None);
    }
    Err(ZfsError::Other(format!(
        "cannot resolve pool member {raw:?} to a device on this node"
    )))
}

fn parse_count(value: &str) -> u64 {
    value.parse().unwrap_or(0)
}

fn parse_importable_block(host_root: &Path, name: &str, block: &str) -> ZfsResult<ImportablePool> {
    let health = parse_pool_health_with_groups(name, block);
    let mut disks = Vec::new();
    collect_pool_member_disks(host_root, &health.config, name, &mut disks)?;
    Ok(ImportablePool {
        name: name.to_string(),
        state: health.state.clone(),
        topology: topology_from_health(&health),
        disks: if disks.is_empty() { None } else { Some(disks) },
    })
}

fn collect_pool_member_disks(
    host_root: &Path,
    devices: &[PoolDevice],
    pool: &str,
    out: &mut Vec<String>,
) -> ZfsResult<()> {
    collect_pool_member_disks_at(host_root, devices, pool, out, true)
}

fn collect_pool_member_disks_at(
    host_root: &Path,
    devices: &[PoolDevice],
    pool: &str,
    out: &mut Vec<String>,
    top_level: bool,
) -> ZfsResult<()> {
    for (index, device) in devices.iter().enumerate() {
        // Only the top-level root row is skipped by pool name; a leaf whose
        // disk alias happens to equal the pool name is still resolved.
        if top_level && index == 0 && device.name == pool {
            if let Some(children) = &device.devices {
                collect_pool_member_disks_at(host_root, children, pool, out, false)?;
            }
            continue;
        }
        if let Some(children) = &device.devices {
            // A non-leaf row is a data vdev (mirror/raidz/…) or an auxiliary
            // group (logs/special/cache/spares/dedup).
            collect_pool_member_disks_at(host_root, children, pool, out, false)?;
            continue;
        }
        let Some(path) = resolve_member_device(host_root, &device.name)? else {
            continue;
        };
        if !out.contains(&path) {
            out.push(path);
        }
    }
    Ok(())
}

/// Active/importable pool topology from a parsed `zpool status -L` /
/// `zpool import` config tree: the top-level data vdev rows under the pool
/// row (auxiliary non-leaf `logs`/`special`/`cache`/`spares`/`dedup` rows are
/// ignored). Groups are classified structurally: a group has children, while
/// a leaf named `logs` is a single-disk data vdev. Uses the same mirror /
/// raidz1-3 / single names as the pool planners. Mixed or unrecognised
/// top-level vdev classes fail closed with an empty string rather than
/// letting the last row overstate redundancy.
pub fn topology_from_health(health: &PoolHealth) -> String {
    let Some(root) = health.config.first() else {
        return String::new();
    };
    let Some(children) = root.devices.as_ref() else {
        return String::new();
    };
    let mut found: Option<&'static str> = None;
    for child in children {
        if is_vdev_group(&child.name) && child.devices.is_some() {
            continue;
        }
        let Some(class) = data_vdev_class(child) else {
            return String::new();
        };
        match found {
            None => found = Some(class),
            Some(existing) if existing != class => return String::new(),
            Some(_) => {}
        }
    }
    found.unwrap_or("").to_string()
}

fn data_vdev_class(child: &PoolDevice) -> Option<&'static str> {
    let Some(children) = child.devices.as_ref() else {
        // A leaf under the pool row is a single-disk top-level vdev, even if
        // its alias is literally `logs`, `cache` or another group name.
        return Some("single");
    };
    if children.is_empty() && !is_vdev_group(&child.name) {
        return Some("single");
    }
    let name = child.name.as_str();
    if is_vdev_group(name) {
        return None;
    }
    if name.starts_with("mirror") {
        Some("mirror")
    } else if name.starts_with("raidz3") {
        Some("raidz3")
    } else if name.starts_with("raidz2") {
        Some("raidz2")
    } else if name.starts_with("raidz") {
        Some("raidz1")
    } else {
        None
    }
}

/// Non-leaf `zpool status` config rows that group spare/log/special vdevs.
fn is_vdev_group(name: &str) -> bool {
    matches!(
        name,
        "cache" | "logs" | "spares" | "spare" | "special" | "dedup"
    )
}

/// Extract the pool's I/O counters from `zpool iostat -v`.
pub fn parse_io_stats(out: &str, pool_name: &str) -> PoolIOStats {
    let mut stats = PoolIOStats::default();
    for line in out.split('\n') {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() >= 7 && fields[0] == pool_name {
            stats.read_ops = fields[3].to_string();
            stats.write_ops = fields[4].to_string();
            stats.read_bw = fields[5].to_string();
            stats.write_bw = fields[6].to_string();
            break;
        }
    }
    stats
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_options_use_the_posix_acltype_and_sa_xattr() {
        let options = default_options();
        // OpenZFS 2.x stores and reports `acltype=posix`; `posixacl` is only an
        // input alias and would read back as `posix`, so the default must not
        // use it (a dataset created this way must report `posix,sa`).
        assert_eq!(options.get("acltype").map(String::as_str), Some("posix"));
        assert_eq!(options.get("xattr").map(String::as_str), Some("sa"));
        assert!(!options.values().any(|v| v == "posixacl"));
        assert_eq!(options.get("compression").map(String::as_str), Some("zstd"));
    }

    #[test]
    fn active_pool_topology_comes_from_the_status_config_tree() {
        let mirror = "  pool: tank\n state: ONLINE\nconfig:\n\n\tNAME STATE READ WRITE CKSUM\n\ttank ONLINE 0 0 0\n\t  mirror-0 ONLINE 0 0 0\n\t    sdb ONLINE 0 0 0\n\t    sdc ONLINE 0 0 0\n\nerrors: No known data errors\n";
        assert_eq!(
            topology_from_health(&parse_pool_health("tank", mirror)),
            "mirror"
        );

        let raidz1 = mirror.replace("mirror-0", "raidz1-0");
        assert_eq!(
            topology_from_health(&parse_pool_health("tank", &raidz1)),
            "raidz1"
        );
        let raidz2 = mirror.replace("mirror-0", "raidz2-0");
        assert_eq!(
            topology_from_health(&parse_pool_health("tank", &raidz2)),
            "raidz2"
        );
        let raidz3 = mirror.replace("mirror-0", "raidz3-0");
        assert_eq!(
            topology_from_health(&parse_pool_health("tank", &raidz3)),
            "raidz3"
        );

        let single = "  pool: tank\n state: ONLINE\nconfig:\n\n\tNAME STATE READ WRITE CKSUM\n\ttank ONLINE 0 0 0\n\t  sdb ONLINE 0 0 0\n\nerrors: No known data errors\n";
        assert_eq!(
            topology_from_health(&parse_pool_health("tank", single)),
            "single"
        );
    }

    #[test]
    fn topology_fails_closed_on_mixed_vdev_classes_and_ignores_aux_groups() {
        let two_mirrors = "  pool: tank\n state: ONLINE\nconfig:\n\n\tNAME STATE READ WRITE CKSUM\n\ttank ONLINE 0 0 0\n\t  mirror-0 ONLINE 0 0 0\n\t    sdb ONLINE 0 0 0\n\t    sdc ONLINE 0 0 0\n\t  mirror-1 ONLINE 0 0 0\n\t    sdd ONLINE 0 0 0\n\t    sde ONLINE 0 0 0\n\nerrors: No known data errors\n";
        assert_eq!(
            topology_from_health(&parse_pool_health("tank", two_mirrors)),
            "mirror"
        );

        let mirror_plus_single = "  pool: tank\n state: ONLINE\nconfig:\n\n\tNAME STATE READ WRITE CKSUM\n\ttank ONLINE 0 0 0\n\t  mirror-0 ONLINE 0 0 0\n\t    sdb ONLINE 0 0 0\n\t    sdc ONLINE 0 0 0\n\t  sdd ONLINE 0 0 0\n\nerrors: No known data errors\n";
        assert_eq!(
            topology_from_health(&parse_pool_health("tank", mirror_plus_single)),
            "",
            "a mirror mixed with a single-disk stripe vdev must not overstate redundancy"
        );

        let mixed_raidz = "  pool: tank\n state: ONLINE\nconfig:\n\n\tNAME STATE READ WRITE CKSUM\n\ttank ONLINE 0 0 0\n\t  mirror-0 ONLINE 0 0 0\n\t    sdb ONLINE 0 0 0\n\t    sdc ONLINE 0 0 0\n\t  raidz1-1 ONLINE 0 0 0\n\t    sdd ONLINE 0 0 0\n\t    sde ONLINE 0 0 0\n\nerrors: No known data errors\n";
        assert_eq!(
            topology_from_health(&parse_pool_health("tank", mixed_raidz)),
            ""
        );

        let with_aux = "  pool: tank\n state: ONLINE\nconfig:\n\n\tNAME STATE READ WRITE CKSUM\n\ttank ONLINE 0 0 0\n\t  raidz2-0 ONLINE 0 0 0\n\t    sdb ONLINE 0 0 0\n\t    sdc ONLINE 0 0 0\n\t    sdd ONLINE 0 0 0\n\t    sde ONLINE 0 0 0\n\tlogs\n\t  sdf ONLINE 0 0 0\n\tspecial\n\t  mirror-1 ONLINE 0 0 0\n\t    sdg ONLINE 0 0 0\n\t    sdh ONLINE 0 0 0\n\tcache\n\t  sdi ONLINE 0 0 0\n\tspares\n\t  sdj AVAIL\n\nerrors: No known data errors\n";
        let topology = topology_from_health(&parse_pool_health_with_groups("tank", with_aux));
        assert_eq!(
            topology, "raidz2",
            "aux groups must not become the data topology"
        );
    }

    fn test_dev(name: &str, devices: Option<Vec<PoolDevice>>) -> PoolDevice {
        PoolDevice {
            name: name.to_string(),
            devices,
            ..Default::default()
        }
    }

    fn test_health(config: Vec<PoolDevice>) -> PoolHealth {
        PoolHealth {
            name: "tank".to_string(),
            config,
            ..Default::default()
        }
    }

    #[test]
    fn topology_fails_closed_on_unclassified_top_level_vdevs() {
        let mirror = || Some(vec![test_dev("sda", None), test_dev("sdb", None)]);
        let draid = test_health(vec![test_dev(
            "tank",
            Some(vec![
                test_dev("mirror-0", mirror()),
                test_dev("draid1-0:abc", Some(vec![test_dev("sdc", None)])),
            ]),
        )]);
        assert_eq!(topology_from_health(&draid), "");

        let replacing = test_health(vec![test_dev(
            "tank",
            Some(vec![
                test_dev("mirror-0", mirror()),
                test_dev(
                    "replacing-0",
                    Some(vec![test_dev("sda", None), test_dev("sdc", None)]),
                ),
            ]),
        )]);
        assert_eq!(topology_from_health(&replacing), "");

        let alias_leaf = test_health(vec![test_dev(
            "tank",
            Some(vec![
                test_dev("mirror-0", mirror()),
                test_dev("/dev/disk/by-id/wwn-0x5000", None),
            ]),
        )]);
        assert_eq!(topology_from_health(&alias_leaf), "");
    }

    #[test]
    fn single_disk_topology_accepts_alias_mapper_and_group_named_leaves() {
        for leaf in [
            "/dev/disk/by-id/ata-SCRATCH",
            "/dev/disk/by-path/pci-0000:00:1f.2-ata-1",
            "dm-0",
            "/dev/dm-0",
            "logs",
            "cache",
            "spares",
            "special",
            "dedup",
        ] {
            let health = test_health(vec![test_dev("tank", Some(vec![test_dev(leaf, None)]))]);
            assert_eq!(topology_from_health(&health), "single", "{leaf}");
        }
    }

    #[test]
    fn resolver_obeys_the_documented_rules_table() {
        #[derive(Clone, Copy)]
        enum Root {
            Main,
            SchemeOnly,
            Empty,
        }
        enum Expected {
            Device(&'static str),
            Fallback,
            Skip,
            Ambiguous,
            FailClosed,
        }

        let main = tempfile::tempdir().unwrap();
        let root = main.path();
        for scheme in ["by-id", "by-label", "by-partlabel", "by-vdev", "by-path"] {
            std::fs::create_dir_all(root.join("dev/disk").join(scheme)).unwrap();
        }
        std::fs::create_dir_all(root.join("dev/mapper")).unwrap();
        for name in [
            "sda",
            "sda1",
            "sdb",
            "sdc",
            "nvme0n1",
            "hda",
            "hda1",
            "mmcblk0",
            "mmcblk0p1",
            "xvda",
            "xvda1",
            "dm-0",
            "null",
            "zd0",
            "file",
        ] {
            std::fs::write(root.join("dev").join(name), b"").unwrap();
        }
        std::fs::write(root.join("outside"), b"").unwrap();
        let link = |path: &str, target: &str| {
            std::os::unix::fs::symlink(target, root.join(path)).unwrap();
        };
        link("dev/disk/by-id/nvme-eui.0025388b2190b0c8", "../../nvme0n1");
        link("dev/disk/by-partlabel/sda", "../../sdc");
        link("dev/disk/by-partlabel/logs", "../../sda");
        link("dev/disk/by-label/1234", "../../sda");
        link("dev/disk/by-partlabel/zd0", "../../sda");
        link("dev/disk/by-vdev/5678", "../../sdb");
        link("dev/disk/by-vdev/zd1", "../../sdb");
        link("dev/mapper/cache", "../sdb");
        link("dev/mapper/dm-alias", "../dm-0");
        link("dev/disk/by-label/x", "../../sda1");
        link("dev/disk/by-id/x", "../../sda");
        link("dev/disk/by-id/x-part1", "../../sda1");
        link("dev/disk/by-id/y", "../../sda");
        link("dev/disk/by-id/y-part1", "../../sda1");
        link("dev/disk/by-label/partonly", "../../sda1");
        link("dev/disk/by-vdev/draid1-0-0", "../../sdb");
        link("dev/disk/by-vdev/spare-1", "../../sdb");
        link("dev/disk/by-label/Ω", "../../sda");
        link("dev/disk/by-label/fxowned", "../../sda");
        link("dev/disk/by-vdev/draid3-0-0", "../../null");
        link("dev/disk/by-partlabel/data..backup", "../../sda");
        link("dev/mapper/vg..vol", "../sdb");
        link("dev/disk/by-id/null-link", "../../null");
        link("dev/disk/by-id/zvol-link", "../../zd0");
        link("dev/disk/by-id/file-link", "../../file");
        link("dev/disk/by-id/dangling", "../../does-not-exist");
        link("dev/disk/by-id/loop", "loop");
        link("dev/disk/by-id/outside-link", "../../../outside");

        let scheme_only = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(scheme_only.path().join("dev/disk/by-partlabel")).unwrap();
        std::fs::write(scheme_only.path().join("dev/sdc"), b"").unwrap();
        std::os::unix::fs::symlink(
            "../../sdc",
            scheme_only.path().join("dev/disk/by-partlabel/sda"),
        )
        .unwrap();

        let empty = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(empty.path().join("dev")).unwrap();
        let long_kernel = format!("sd{}", "a".repeat(300));

        let table: Vec<(Root, &str, Expected)> = vec![
            (
                Root::Main,
                "nvme-eui.0025388b2190b0c8",
                Expected::Device("/dev/nvme0n1"),
            ),
            (
                Root::Main,
                "/dev/disk/by-id/nvme-eui.0025388b2190b0c8",
                Expected::Device("/dev/nvme0n1"),
            ),
            (Root::Main, "sda", Expected::Ambiguous),
            (Root::Main, "x", Expected::Ambiguous),
            (Root::Main, "logs", Expected::Device("/dev/sda")),
            (Root::Main, "cache", Expected::Device("/dev/sdb")),
            (Root::Main, "partonly", Expected::Device("/dev/sda1")),
            (Root::Main, "y", Expected::Device("/dev/sda")),
            (Root::Main, "y-part1", Expected::Device("/dev/sda1")),
            (Root::Main, "x-part1", Expected::Device("/dev/sda1")),
            (Root::Main, "1234", Expected::Device("/dev/sda")),
            (Root::Main, "zd0", Expected::Device("/dev/sda")),
            (Root::Main, "5678", Expected::Device("/dev/sdb")),
            (Root::Main, "zd1", Expected::Device("/dev/sdb")),
            (Root::Main, "draid1-0-0", Expected::Device("/dev/sdb")),
            (Root::Main, "spare-1", Expected::Device("/dev/sdb")),
            (Root::Main, "data..backup", Expected::Device("/dev/sda")),
            (Root::Main, "vg..vol", Expected::Device("/dev/sdb")),
            (Root::Main, "Ω", Expected::Device("/dev/sda")),
            (Root::Main, "fxowned", Expected::Device("/dev/sda")),
            (Root::Main, "dm-0", Expected::Device("/dev/dm-0")),
            (Root::Main, "dm-alias", Expected::Device("/dev/dm-0")),
            (Root::Main, "xvda1", Expected::Device("/dev/xvda1")),
            (Root::Main, "mmcblk0p1", Expected::Device("/dev/mmcblk0p1")),
            (Root::Main, "hda1", Expected::Device("/dev/hda1")),
            (Root::Main, "xvda", Expected::Device("/dev/xvda")),
            (Root::Main, "mmcblk0", Expected::Device("/dev/mmcblk0")),
            (Root::Main, "hda", Expected::Device("/dev/hda")),
            (Root::Main, "/dev/zd0", Expected::Skip),
            (Root::Main, "/dev/zvol/tank/vol", Expected::Skip),
            (Root::Main, "zd9", Expected::Skip),
            (Root::Main, "99999999999999999999", Expected::Skip),
            (Root::Main, "zvol/helper/data", Expected::Skip),
            (Root::Main, "./foo", Expected::Skip),
            (Root::Main, "spares", Expected::Skip),
            (Root::Main, "special", Expected::Skip),
            (Root::Main, "dedup", Expected::Skip),
            (Root::Main, "draid2-0-0", Expected::Skip),
            (Root::Main, "draid3-0-0", Expected::Skip),
            (Root::Main, "indirect-9", Expected::Skip),
            (Root::Main, "removing-2", Expected::Skip),
            (Root::Main, "spare-9", Expected::Skip),
            (Root::Main, "wwn-0xdead", Expected::FailClosed),
            (Root::Main, "null-link", Expected::FailClosed),
            (Root::Main, "zvol-link", Expected::FailClosed),
            (Root::Main, "file-link", Expected::FailClosed),
            (Root::Main, "dangling", Expected::FailClosed),
            (Root::Main, "loop", Expected::FailClosed),
            (Root::Main, "outside-link", Expected::FailClosed),
            (Root::Main, "nvmeXpY", Expected::FailClosed),
            (Root::Main, "../sda", Expected::FailClosed),
            (Root::Main, "../../sda", Expected::FailClosed),
            (Root::Main, "a..b", Expected::FailClosed),
            (Root::Main, "/dev/1234", Expected::FailClosed),
            (Root::Main, "/etc/passwd", Expected::FailClosed),
            (Root::Main, "//sda", Expected::FailClosed),
            (Root::Main, "/", Expected::FailClosed),
            (Root::Main, "/var/lib/disk", Expected::FailClosed),
            (Root::Main, "", Expected::FailClosed),
            (Root::Main, "   ", Expected::FailClosed),
            (Root::Main, ".", Expected::FailClosed),
            (Root::Main, "..", Expected::FailClosed),
            (Root::Main, "/dev/../etc/passwd", Expected::FailClosed),
            (Root::Main, "SDA", Expected::FailClosed),
            (Root::Main, "Logs", Expected::FailClosed),
            (Root::Main, "DRAID1-0-0", Expected::FailClosed),
            (Root::Main, "ZD0", Expected::FailClosed),
            (Root::Main, "Ω2", Expected::FailClosed),
            (Root::Main, "sda ONLINE 0 0 0", Expected::FailClosed),
            (Root::Main, "logs ONLINE", Expected::FailClosed),
            (Root::Main, " logs ", Expected::Device("/dev/sda")),
            (Root::Main, " sda ", Expected::Ambiguous),
            (Root::SchemeOnly, "sda", Expected::Device("/dev/sdc")),
            (Root::Empty, "sda", Expected::Fallback),
            (Root::Empty, "hda1", Expected::Fallback),
            (Root::Empty, "/dev/nvme0n1", Expected::Fallback),
            (Root::Empty, long_kernel.as_str(), Expected::Fallback),
            (Root::Empty, "draid1-0-0", Expected::Skip),
            (Root::Empty, "wwn-0xdead", Expected::FailClosed),
            (Root::Empty, "nvmeXpY", Expected::FailClosed),
        ];

        for (case_root, input, expected) in table {
            let host = match case_root {
                Root::Main => root,
                Root::SchemeOnly => scheme_only.path(),
                Root::Empty => empty.path(),
            };
            match expected {
                Expected::Device(want) => {
                    assert_eq!(
                        resolve_member_device(host, input).unwrap().as_deref(),
                        Some(want),
                        "input {input:?}"
                    );
                }
                Expected::Fallback => {
                    let bare = input.trim().strip_prefix("/dev/").unwrap_or(input.trim());
                    assert_eq!(
                        resolve_member_device(host, input).unwrap(),
                        Some(format!("/dev/{bare}")),
                        "input {input:?}"
                    );
                }
                Expected::Skip => {
                    assert_eq!(
                        resolve_member_device(host, input).unwrap(),
                        None,
                        "input {input:?}"
                    );
                }
                Expected::Ambiguous => {
                    let err = resolve_member_device(host, input).unwrap_err();
                    assert!(
                        err.to_string().contains("ambiguous pool member alias"),
                        "input {input:?}: {err}"
                    );
                }
                Expected::FailClosed => {
                    let err = resolve_member_device(host, input).unwrap_err();
                    assert!(
                        err.to_string().contains("cannot resolve pool member"),
                        "input {input:?}: {err}"
                    );
                }
            }
        }

        // Group-named and numeric/zvol-named aliases are collected as whole
        // disks; a non-root leaf named like the pool is resolved; partition
        // aliases stay literal.
        let collect = |pool: &str, leaves: &[&str]| {
            let config = vec![test_dev(
                pool,
                Some(leaves.iter().map(|name| test_dev(name, None)).collect()),
            )];
            let mut disks = Vec::new();
            collect_pool_member_disks(root, &config, pool, &mut disks).expect("collect aliases");
            disks.sort();
            disks
        };
        assert_eq!(
            collect("tank", &["logs", "cache"]),
            vec!["/dev/sda", "/dev/sdb"]
        );
        assert_eq!(
            collect("tank", &["1234", "cache"]),
            vec!["/dev/sda", "/dev/sdb"]
        );
        assert_eq!(collect("tank", &["zd0", "logs"]), vec!["/dev/sda"]);
        assert_eq!(collect("fxowned", &["fxowned"]), vec!["/dev/sda"]);
        assert_eq!(
            collect("tank", &["y", "y-part1"]),
            vec!["/dev/sda", "/dev/sda1"]
        );
    }

    #[test]
    fn member_disks_use_tree_shape_and_resolve_aliases_or_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for scheme in ["by-id", "by-path", "by-vdev", "by-label"] {
            std::fs::create_dir_all(root.join("dev/disk").join(scheme)).unwrap();
        }
        for name in ["sda", "sdc", "sdd", "sde", "dm-0"] {
            std::fs::write(root.join("dev").join(name), b"").unwrap();
        }
        std::os::unix::fs::symlink("../../sda", root.join("dev/disk/by-id/wwn-0x5000")).unwrap();
        std::os::unix::fs::symlink(
            "../../sdc",
            root.join("dev/disk/by-path/pci-0000:00:1f.2-ata-1"),
        )
        .unwrap();
        std::os::unix::fs::symlink("../../sdd", root.join("dev/disk/by-vdev/slot-0")).unwrap();
        std::os::unix::fs::symlink("../../sde", root.join("dev/disk/by-label/scratch")).unwrap();

        let config = vec![
            test_dev(
                "tank",
                Some(vec![test_dev(
                    "mirror-0",
                    Some(vec![
                        test_dev("wwn-0x5000", None),
                        test_dev("dm-0", None),
                        test_dev("/dev/disk/by-path/pci-0000:00:1f.2-ata-1", None),
                        test_dev("slot-0", None),
                        test_dev("scratch", None),
                        test_dev("12345678901234567890", None),
                        test_dev("zvol/helper/data", None),
                    ]),
                )]),
            ),
            test_dev("logs", Some(vec![test_dev("zvol/helper/log", None)])),
        ];
        let mut disks = Vec::new();
        collect_pool_member_disks(root, &config, "tank", &mut disks).expect("member disks");
        disks.sort();
        assert_eq!(
            disks,
            vec!["/dev/dm-0", "/dev/sda", "/dev/sdc", "/dev/sdd", "/dev/sde"]
        );

        let unresolved = test_health(vec![test_dev(
            "tank",
            Some(vec![test_dev("wwn-0xdead", None)]),
        )]);
        let err = collect_pool_member_disks(root, &unresolved.config, "tank", &mut Vec::new())
            .expect_err("an unresolved alias must fail closed");
        assert!(
            err.to_string().contains("cannot resolve pool member"),
            "{err}"
        );
    }

    #[test]
    fn member_disks_resolve_real_aliases_that_look_synthetic() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("dev/disk/by-label")).unwrap();
        std::fs::create_dir_all(root.join("dev/disk/by-vdev")).unwrap();
        for name in ["sda", "sdb"] {
            std::fs::write(root.join("dev").join(name), b"").unwrap();
        }
        std::os::unix::fs::symlink("../../sda", root.join("dev/disk/by-label/spare-1")).unwrap();
        std::os::unix::fs::symlink("../../sdb", root.join("dev/disk/by-vdev/draid1-0-0")).unwrap();
        let config = vec![test_dev(
            "tank",
            Some(vec![test_dev(
                "mirror-0",
                Some(vec![
                    test_dev("spare-1", None),
                    test_dev("draid1-0-0", None),
                ]),
            )]),
        )];
        let mut disks = Vec::new();
        collect_pool_member_disks(root, &config, "tank", &mut disks).expect("aliases resolve");
        disks.sort();
        assert_eq!(disks, vec!["/dev/sda", "/dev/sdb"]);
    }

    #[test]
    fn member_disks_fail_closed_on_ambiguous_bare_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("dev/disk/by-label")).unwrap();
        std::fs::create_dir_all(root.join("dev/disk/by-vdev")).unwrap();
        for name in ["sda", "sdc"] {
            std::fs::write(root.join("dev").join(name), b"").unwrap();
        }
        std::os::unix::fs::symlink("../../sda", root.join("dev/disk/by-label/slot-0")).unwrap();
        std::os::unix::fs::symlink("../../sdc", root.join("dev/disk/by-vdev/slot-0")).unwrap();
        // The same basename under two schemes pointing at the same disk agrees.
        std::os::unix::fs::symlink("../../sda", root.join("dev/disk/by-label/agree-0")).unwrap();
        std::os::unix::fs::symlink("../../sda", root.join("dev/disk/by-vdev/agree-0")).unwrap();

        let ambiguous = test_health(vec![test_dev("tank", Some(vec![test_dev("slot-0", None)]))]);
        let err = collect_pool_member_disks(root, &ambiguous.config, "tank", &mut Vec::new())
            .expect_err("an ambiguous bare alias must fail closed");
        assert!(
            err.to_string().contains("ambiguous pool member alias")
                && err.to_string().contains("/dev/sda")
                && err.to_string().contains("/dev/sdc"),
            "{err}"
        );

        let agreeing = test_health(vec![test_dev(
            "tank",
            Some(vec![test_dev("agree-0", None)]),
        )]);
        let mut disks = Vec::new();
        collect_pool_member_disks(root, &agreeing.config, "tank", &mut disks)
            .expect("agreeing schemes resolve");
        assert_eq!(disks, vec!["/dev/sda"]);
    }

    #[test]
    fn member_disks_skip_synthetic_vdev_labels() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("dev")).unwrap();
        for name in ["sda", "sdb", "sdc", "sdd"] {
            std::fs::write(root.join("dev").join(name), b"").unwrap();
        }
        let config = vec![
            test_dev(
                "fxraid",
                Some(vec![test_dev(
                    "draid1-0",
                    Some(vec![
                        test_dev("sda", None),
                        test_dev("sdb", None),
                        test_dev("spare-0", Some(vec![test_dev("draid1-0-0", None)])),
                    ]),
                )]),
            ),
            test_dev("spares", Some(vec![test_dev("draid1-0-0", None)])),
            test_dev("indirect-3", None),
            test_dev("removing-2", None),
            test_dev("replacing-0", Some(vec![test_dev("sdc", None)])),
        ];
        let mut disks = Vec::new();
        collect_pool_member_disks(root, &config, "fxraid", &mut disks)
            .expect("synthetic labels must not fail the listing");
        disks.sort();
        assert_eq!(disks, vec!["/dev/sda", "/dev/sdb", "/dev/sdc"]);
    }

    #[test]
    fn member_disks_keep_whole_disk_aux_members() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("dev")).unwrap();
        for name in ["sda", "sdb", "sdd", "sde", "sdf"] {
            std::fs::write(root.join("dev").join(name), b"").unwrap();
        }
        let config = vec![
            test_dev(
                "fxaux",
                Some(vec![test_dev(
                    "mirror-0",
                    Some(vec![test_dev("sda", None), test_dev("sdb", None)]),
                )]),
            ),
            test_dev("logs", Some(vec![test_dev("sdd", None)])),
            test_dev("cache", Some(vec![test_dev("sde", None)])),
            test_dev("spares", Some(vec![test_dev("sdf", None)])),
        ];
        let mut disks = Vec::new();
        collect_pool_member_disks(root, &config, "fxaux", &mut disks).expect("aux members");
        disks.sort();
        assert_eq!(
            disks,
            vec!["/dev/sda", "/dev/sdb", "/dev/sdd", "/dev/sde", "/dev/sdf"]
        );
    }

    #[test]
    fn parse_expand_reads_an_in_progress_block() {
        let out = "  pool: tank\n state: ONLINE\nexpand: expansion of raidz2-0 in progress since Sun Nov 17 18:48:14 2024\n\t1.48T / 17.9T copied at 171M/s, 8.30% done, 1 days 03:56:00 to go\nconfig:\n\tNAME STATE\n\ttank ONLINE\n\nerrors: No known data errors\n";
        let expand = parse_expand(out).expect("expand block");
        assert_eq!(expand.vdev, "raidz2-0");
        assert!(expand.in_progress);
        assert_eq!(expand.copied, "1.48T");
        assert_eq!(expand.total, "17.9T");
        assert_eq!(expand.percent, "8.30");
        assert_eq!(expand.rate, "171M/s");
        assert_eq!(expand.remaining, "1 days 03:56:00");
    }

    #[test]
    fn parse_expand_reads_a_completed_block() {
        let out = "  pool: tank\n state: ONLINE\nexpand: expanded raidz1-1 copied 10.8T in 17:02:49, on Sat Apr 26 13:27:08 2025\nconfig:\n\tNAME STATE\n\ttank ONLINE\n\n";
        let expand = parse_expand(out).expect("expand block");
        assert_eq!(expand.vdev, "raidz1-1");
        assert_eq!(expand.state, "completed");
        assert!(!expand.in_progress);
        assert_eq!(expand.copied, "10.8T");
        assert!(expand.percent.is_empty());
    }

    #[test]
    fn parse_expand_returns_none_without_the_block() {
        assert!(parse_expand("  pool: tank\n state: ONLINE\nconfig:\n\n").is_none());
    }

    #[test]
    fn io_stats_are_read_from_the_pool_row() {
        // A realistic `zpool iostat -v <pool> 1 1` block: a header, the
        // pool row, and indented vdev rows that must not win the match.
        let out = "\
              capacity     operations     bandwidth
pool        alloc   free   read  write   read  write
----------  -----  -----  -----  -----  -----  -----
tank        1.2T   3.4T    123    456  1.2M   3.4M
  mirror-0  1.2T   3.4T    123    456  1.2M   3.4M
    sda     1.2T   3.4T    111    222  1.1M   3.3M
    sdb     1.2T   3.4T     12     34  100K   100K
----------  -----  -----  -----  -----  -----  -----
";
        let stats = parse_io_stats(out, "tank");
        assert_eq!(stats.read_ops, "123", "read ops come from field 4");
        assert_eq!(stats.write_ops, "456", "write ops come from field 5");
        assert_eq!(stats.read_bw, "1.2M", "read bandwidth comes from field 6");
        assert_eq!(stats.write_bw, "3.4M", "write bandwidth comes from field 7");
    }

    #[test]
    fn io_stats_of_another_pool_are_left_empty() {
        // A different pool name, the header row and a short row must all be
        // ignored, leaving the default (empty) stats.
        let out = "\
pool        alloc   free   read  write   read  write
----------  -----  -----  -----  -----  -----  -----
other       1.2T   3.4T    123    456  1.2M   3.4M
tank        1.2T   3.4T
";
        let stats = parse_io_stats(out, "tank");
        assert_eq!(stats.read_ops, "", "a short pool row must be ignored");
        assert_eq!(stats.write_ops, "", "a short pool row must be ignored");
        assert_eq!(stats.read_bw, "", "a short pool row must be ignored");
        assert_eq!(stats.write_bw, "", "a short pool row must be ignored");
    }

    #[test]
    fn fragmentation_is_parsed_exactly_and_never_invented() {
        // `-p` prints the exact numeric percent; a human run may add `%`.
        assert_eq!(parse_fragmentation("12.5"), Some(12.5));
        assert_eq!(parse_fragmentation("12.500000"), Some(12.5));
        assert_eq!(parse_fragmentation("0"), Some(0.0));
        assert_eq!(parse_fragmentation("100"), Some(100.0));
        assert_eq!(parse_fragmentation("7%"), Some(7.0));
        // `zpool` prints `-` when the pool cannot report it yet: absent, not 0.
        assert_eq!(parse_fragmentation("-"), None);
        assert_eq!(parse_fragmentation(""), None);
        assert_eq!(parse_fragmentation("n/a"), None);
        assert_eq!(parse_fragmentation("150"), None);
        assert_eq!(parse_fragmentation("-1"), None);
    }

    #[test]
    fn parse_scan_reads_a_resilver_in_progress_with_its_continuation() {
        let out = "\
  pool: tank
 state: DEGRADED
  scan: resilver in progress since Sun Jan  4 01:00:00 2026
        1.20T / 3.40T scanned at 171M/s, 35.20% done, 00:42:00 to go
config:

\tNAME STATE
\ttank DEGRADED
\terror No known data errors
";
        let scan = parse_scan(out).expect("scan block");
        assert_eq!(scan.function, "resilver");
        assert_eq!(scan.state, "in progress");
        assert!(scan.in_progress);
        assert_eq!(scan.percent, "35.20");
        assert_eq!(scan.rate, "171M/s");
        assert_eq!(scan.remaining, "00:42:00");
        assert!(scan.detail.contains("scanned"), "{}", scan.detail);
    }

    #[test]
    fn parse_scan_reads_a_finished_scrub() {
        let out = "  pool: tank\n state: ONLINE\n  scan: scrub repaired 0B in 00:01:23 with 0 errors on Sun Nov 17 02:00:00 2024\nconfig:\n\n\tNAME STATE\n\ttank ONLINE\n";
        let scan = parse_scan(out).expect("scan block");
        assert_eq!(scan.function, "scrub");
        assert_eq!(scan.state, "completed");
        assert!(!scan.in_progress);
        assert!(scan.percent.is_empty());
        assert!(scan.rate.is_empty());
    }

    #[test]
    fn parse_scan_reads_a_finished_resilver() {
        // A finished replace/attach resilver prints `resilvered …` (past tense),
        // not `resilver … finished`; it must read as a completed resilver.
        let out = "  pool: tank\n state: ONLINE\n  scan: resilvered 1.20T in 00:42:00 with 0 errors on Sun Jan  4 02:00:00 2026\nconfig:\n\n\tNAME STATE\n\ttank ONLINE\n";
        let scan = parse_scan(out).expect("scan block");
        assert_eq!(scan.function, "resilver");
        assert_eq!(scan.state, "completed");
        assert!(!scan.in_progress);
    }

    #[test]
    fn parse_scan_returns_none_without_a_block() {
        assert!(parse_scan("  pool: tank\n state: ONLINE\nconfig:\n\n").is_none());
    }

    #[test]
    fn parse_scan_does_not_report_canceled_paused_or_none_as_completed() {
        for out in [
            // A canceled scrub never finished; it must not read as completed.
            "  pool: tank\n state: ONLINE\n  scan: scrub canceled on Sun Jan  4 01:00:00 2026\nconfig:\n\n\tNAME STATE\n\ttank ONLINE\n",
            // Paused resilver carries no completion.
            "  pool: tank\n state: DEGRADED\n  scan: resilver paused on Sun Jan  4 01:00:00 2026\nconfig:\n\n\tNAME STATE\n\ttank DEGRADED\n",
            // No scrub has run yet.
            "  pool: tank\n state: ONLINE\n  scan: none requested\nconfig:\n\n\tNAME STATE\n\ttank ONLINE\n",
        ] {
            assert!(parse_scan(out).is_none(), "{out}");
        }
    }
}
