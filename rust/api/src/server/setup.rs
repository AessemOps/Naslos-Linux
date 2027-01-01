//! Guided storage setup: planner endpoint, consent-bound apply job and job
//! polling (FR-SETUP; package E2 of the 1.0 roadmap).
//!
//! The planner is read-only: `POST /api/setup/plan` discovers the node's real
//! disks, filters out system/pool/exported/labelled disks, groups the rest by
//! media kind (HDD vs SSD/NVMe, never mixed) and similar size, and offers the
//! `most-space`, `balanced` and `most-protection` layouts with usable bytes,
//! tolerated failures, warnings and unassigned reasons. It also lists
//! importable pools and what the API's records say they contain (datasets,
//! shares, apps and VMs).
//!
//! `POST /api/setup/apply` schedules a background job (admin-only, audited by
//! the shared middleware). The request must carry the consent token minted by
//! the planner for the exact plan and disk serials; changing the plan, a pool
//! name, a disk serial/size or adding/removing a disk aborts apply with `409`.
//! A disk with data is only erased when `eraseConsent` names its serial.
//! Existing active pools are never touched unless the operator chose
//! `startFresh` for a fresh plan and typed the confirmation phrase; a normal
//! create apply runs only while no pool exists (D11). Import apply is allowed
//! while a pool exists because it adds a pool rather than replacing one.
//!
//! The job reuses the existing pool create/import paths (including their disk
//! guards) and the existing SMART self-test scheduler state for the optional
//! "check drives first" step; it adds no new `zpool`/`zfs`/`smartctl` code.
//!
//! This module also owns the first-run setup state endpoints from E1
//! (`GET /api/setup/state`, `PUT /api/setup/steps/{step}`,
//! `POST /api/setup/complete`, `POST /api/setup/rerun`) and the migration seed
//! reconciliation against the agent's authoritative pool list (FR-EASY-01/02).

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use crate::agent::{Pool, SelfTestKind};
use crate::json;
use crate::node_settings::StepStatus;
use crate::setup::{
    ConsentDisk, ConsentPayload, ConsentPool, ConsentSigner, CONSENT_TOKEN_VERSION,
};
use crate::state::AppState;
use crate::talos::{
    PlannerDisk, PlannerDiskView, PlannerOptions, PlannerOutput, StoragePlan, VolumeAdvisor,
    PLAN_BALANCED, PLAN_MOST_PROTECTION, PLAN_MOST_SPACE,
};

#[derive(Debug)]
struct ApiErr {
    status: StatusCode,
    message: String,
    code: Option<&'static str>,
}

impl ApiErr {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            code: None,
        }
    }

    fn coded(status: StatusCode, message: impl Into<String>, code: &'static str) -> Self {
        Self {
            status,
            message: message.into(),
            code: Some(code),
        }
    }

    fn from_tuple((status, message): (StatusCode, String)) -> Self {
        Self::new(status, message)
    }
}

const START_FRESH_CONFIRMATION: &str = "start fresh";
const CONFIGURED_POOL_DEFAULT: &str = "tank";

/// Per-process setup state: the consent HMAC key and the in-memory apply jobs.
pub struct SetupState {
    signer: ConsentSigner,
    jobs: SetupJobManager,
}

impl SetupState {
    /// Production constructor. A failure to obtain OS randomness is fatal at
    /// startup (the API refuses to mint forgeable consent tokens).
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            signer: ConsentSigner::new()?,
            jobs: SetupJobManager::new(),
        })
    }

    /// Test constructor with a fixed key and empty job list.
    pub fn for_test() -> Self {
        Self {
            signer: ConsentSigner::for_test(),
            jobs: SetupJobManager::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// Apply job model (in-memory; the pools are the durable outcome)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SetupJobState {
    Running,
    Succeeded,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SetupStepState {
    Pending,
    Running,
    Succeeded,
    Failed,
    Skipped,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupJobStep {
    pub id: String,
    pub label: String,
    pub state: SetupStepState,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupJobProgress {
    pub completed: usize,
    pub total: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupJobPublic {
    pub id: String,
    /// `"create"` or `"import"`.
    pub action: String,
    #[serde(rename = "poolNames")]
    pub pool_names: Vec<String>,
    pub state: SetupJobState,
    #[serde(rename = "startedAt")]
    pub started_at: DateTime<Utc>,
    #[serde(rename = "finishedAt", skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
    pub steps: Vec<SetupJobStep>,
    pub progress: SetupJobProgress,
}

pub struct SetupJob {
    public: Mutex<SetupJobPublic>,
}

impl SetupJob {
    fn new(action: &str, pool_names: Vec<String>, steps: Vec<(String, String)>) -> Self {
        let steps = steps
            .into_iter()
            .map(|(id, label)| SetupJobStep {
                id,
                label,
                state: SetupStepState::Pending,
                message: String::new(),
                started_at: None,
                finished_at: None,
            })
            .collect::<Vec<_>>();
        let total = steps.len();
        Self {
            public: Mutex::new(SetupJobPublic {
                id: random_job_id(),
                action: action.to_string(),
                pool_names,
                state: SetupJobState::Running,
                started_at: Utc::now(),
                finished_at: None,
                error: String::new(),
                steps,
                progress: SetupJobProgress {
                    completed: 0,
                    total,
                },
            }),
        }
    }

    pub fn id(&self) -> String {
        self.public.lock().unwrap().id.clone()
    }

    pub fn snapshot(&self) -> SetupJobPublic {
        self.public.lock().unwrap().clone()
    }

    fn state(&self) -> SetupJobState {
        self.public.lock().unwrap().state
    }

    fn append_steps(&self, steps: Vec<(String, String)>) {
        let mut public = self.public.lock().unwrap();
        for (id, label) in steps {
            if public.steps.iter().any(|step| step.id == id) {
                continue;
            }
            public.steps.push(SetupJobStep {
                id,
                label,
                state: SetupStepState::Pending,
                message: String::new(),
                started_at: None,
                finished_at: None,
            });
        }
        recalc_progress(&mut public);
    }

    fn begin_step(&self, id: &str) {
        let mut public = self.public.lock().unwrap();
        if let Some(step) = public.steps.iter_mut().find(|s| s.id == id) {
            step.state = SetupStepState::Running;
            step.started_at = Some(Utc::now());
            step.message.clear();
        }
        recalc_progress(&mut public);
    }

    fn complete_step(&self, id: &str, message: impl Into<String>, skipped: bool) {
        let mut public = self.public.lock().unwrap();
        if let Some(step) = public.steps.iter_mut().find(|s| s.id == id) {
            step.state = if skipped {
                SetupStepState::Skipped
            } else {
                SetupStepState::Succeeded
            };
            step.message = message.into();
            step.finished_at = Some(Utc::now());
        }
        recalc_progress(&mut public);
    }

    fn fail_step(&self, id: &str, message: &str) {
        let mut public = self.public.lock().unwrap();
        if let Some(step) = public.steps.iter_mut().find(|s| s.id == id) {
            step.state = SetupStepState::Failed;
            step.message = message.to_string();
            step.finished_at = Some(Utc::now());
        }
        recalc_progress(&mut public);
    }

    fn finish_success(&self) {
        let mut public = self.public.lock().unwrap();
        if public.state == SetupJobState::Running {
            public.state = SetupJobState::Succeeded;
            public.finished_at = Some(Utc::now());
        }
        recalc_progress(&mut public);
    }

    fn finish_failed(&self, error: &str) {
        let mut public = self.public.lock().unwrap();
        if public.state == SetupJobState::Running {
            public.state = SetupJobState::Failed;
            public.error = error.to_string();
            public.finished_at = Some(Utc::now());
        }
        recalc_progress(&mut public);
    }
}

fn recalc_progress(public: &mut SetupJobPublic) {
    public.progress.total = public.steps.len();
    public.progress.completed = public
        .steps
        .iter()
        .filter(|step| {
            matches!(
                step.state,
                SetupStepState::Succeeded | SetupStepState::Failed | SetupStepState::Skipped
            )
        })
        .count();
}

/// Keeps every running job plus the newest 20 finished ones. Only one setup
/// job may run at a time: the apply steps mutate the node's pools globally.
#[derive(Default)]
pub struct SetupJobManager {
    inner: Mutex<JobManagerInner>,
}

#[derive(Default)]
struct JobManagerInner {
    jobs: HashMap<String, Arc<SetupJob>>,
    order: Vec<String>,
}

impl SetupJobManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn running(&self) -> Option<SetupJobPublic> {
        let inner = self.inner.lock().unwrap();
        inner
            .jobs
            .values()
            .find(|job| job.state() == SetupJobState::Running)
            .map(|job| job.snapshot())
    }

    #[allow(clippy::result_large_err)]
    pub fn add_if_idle(&self, job: Arc<SetupJob>) -> Result<(), SetupJobPublic> {
        let mut inner = self.inner.lock().unwrap();
        if let Some(running) = inner
            .jobs
            .values()
            .find(|existing| existing.state() == SetupJobState::Running)
        {
            return Err(running.snapshot());
        }
        let id = job.id();
        inner.jobs.insert(id.clone(), job);
        inner.order.push(id);
        prune_job_map(&mut inner);
        Ok(())
    }

    /// Keep every running job plus the newest 20 finished jobs. Called on
    /// insert and again when a job reaches a terminal state (so a job that was
    /// exempt while running cannot leave 21 finished entries visible).
    pub fn prune(&self) {
        prune_job_map(&mut self.inner.lock().unwrap());
    }

    pub fn get(&self, id: &str) -> Option<Arc<SetupJob>> {
        self.inner.lock().unwrap().jobs.get(id).cloned()
    }

    pub fn list(&self) -> Vec<SetupJobPublic> {
        let mut inner = self.inner.lock().unwrap();
        prune_job_map(&mut inner);
        inner
            .order
            .iter()
            .filter_map(|id| inner.jobs.get(id).map(|job| job.snapshot()))
            .collect()
    }
}

fn prune_job_map(inner: &mut JobManagerInner) {
    let mut kept: Vec<String> = Vec::new();
    let mut finished = 0usize;
    for job_id in inner.order.iter().rev() {
        if let Some(existing) = inner.jobs.get(job_id) {
            let running = existing.state() == SetupJobState::Running;
            if running || finished < 20 {
                kept.push(job_id.clone());
                if !running {
                    finished += 1;
                }
            }
        }
    }
    kept.reverse();
    inner.jobs.retain(|id, _| kept.contains(id));
    inner.order = kept;
}

fn random_job_id() -> String {
    let mut buf = [0u8; 16];
    if getrandom::fill(&mut buf).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        return format!("setup-{nanos:x}");
    }
    format!(
        "setup-{}",
        buf.iter().map(|b| format!("{b:02x}")).collect::<String>()
    )
}

// ---------------------------------------------------------------------------
// Live discovery and planner glue
// ---------------------------------------------------------------------------

struct LiveCluster {
    disks: Vec<crate::talos::Disk>,
    signatures: HashMap<String, Vec<String>>,
    pools: Vec<Pool>,
    importable: Vec<crate::agent::ImportablePool>,
}

async fn gather_live(state: &AppState) -> Result<LiveCluster, ApiErr> {
    let talos = state.talos.clone().ok_or_else(|| {
        ApiErr::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Talos client not configured",
        )
    })?;
    let disks = talos
        .get_discovered_volumes()
        .await
        .map_err(|e| ApiErr::new(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let signatures = talos.get_discovered_signatures().await.map_err(|e| {
        ApiErr::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("cannot verify disk contents: {e}"),
        )
    })?;
    let agent = state
        .agent
        .clone()
        .ok_or_else(|| ApiErr::new(StatusCode::BAD_GATEWAY, "agent client not configured"))?;
    // Strict reading for planning/apply: a pool whose status/member read
    // failed must not be bound with an empty disk list or planned around.
    let pools = agent.list_pools_strict().await.map_err(|e| {
        ApiErr::new(
            StatusCode::BAD_GATEWAY,
            format!("strict pool listing failed: {}", e.message),
        )
    })?;
    for pool in &pools {
        if pool.disks.is_empty() {
            return Err(ApiErr::new(
                StatusCode::BAD_GATEWAY,
                format!(
                    "existing pool {:?} has no readable member disks; refusing to plan or apply",
                    pool.name
                ),
            ));
        }
        if pool.topology.trim().is_empty() {
            return Err(ApiErr::new(
                StatusCode::BAD_GATEWAY,
                format!(
                    "existing pool {:?} has no readable topology; refusing to plan or apply",
                    pool.name
                ),
            ));
        }
    }
    let importable = agent
        .list_importable_pools()
        .await
        .map_err(|e| ApiErr::from_tuple(super::zfs::agent_failure(&e)))?;
    Ok(LiveCluster {
        disks,
        signatures,
        pools,
        importable,
    })
}

fn disk_kind(d: &crate::talos::Disk) -> &'static str {
    match d.disk_type.as_str() {
        "HDD" => "HDD",
        "SSD" | "NVME" | "SD" => "SSD",
        _ if d.rotational => "HDD",
        _ => "UNKNOWN",
    }
}

pub(crate) fn canonical_disk_key(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(whole) = super::zfs::whole_disk_path(trimmed) {
        return whole;
    }
    trimmed.to_string()
}

fn member_map(pools: &[Pool]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pool in pools {
        for disk in &pool.disks {
            map.entry(canonical_disk_key(disk))
                .or_insert_with(|| pool.name.clone());
        }
    }
    map
}

fn importable_map(pools: &[crate::agent::ImportablePool]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pool in pools {
        for disk in &pool.disks {
            map.entry(canonical_disk_key(disk))
                .or_insert_with(|| pool.name.clone());
        }
    }
    map
}

fn planner_input(live: &LiveCluster) -> Vec<PlannerDisk> {
    let in_pool = member_map(&live.pools);
    let importable = importable_map(&live.importable);
    let mut disks = Vec::new();
    for disk in &live.disks {
        if disk.cdrom || super::disks::is_virtual_device(&disk.device_name) {
            continue;
        }
        let key = canonical_disk_key(&disk.device_name);
        disks.push(PlannerDisk {
            device_path: disk.device_name.clone(),
            size: disk.size,
            is_system_disk: disk.system_disk,
            model: disk.model.clone(),
            serial: disk.serial.clone(),
            kind: disk_kind(disk).to_string(),
            signatures: live
                .signatures
                .get(&disk.device_name)
                .cloned()
                .unwrap_or_default(),
            in_pool: in_pool.get(&key).cloned(),
            importable_pool: importable.get(&key).cloned(),
        });
    }
    disks
}

fn reserved_pool_names(live: &LiveCluster, start_fresh: bool) -> Vec<String> {
    let mut names: Vec<String> = live
        .importable
        .iter()
        .map(|pool| pool.name.clone())
        .collect();
    if !start_fresh {
        names.extend(live.pools.iter().map(|pool| pool.name.clone()));
    }
    names.sort();
    names.dedup();
    names
}

fn planner_options(pool_name: &str, start_fresh: bool, live: &LiveCluster) -> PlannerOptions {
    PlannerOptions {
        pool_name: pool_name.to_string(),
        start_fresh,
        reserved_pool_names: reserved_pool_names(live, start_fresh),
    }
}

fn existing_pool_disks(pool: &Pool, planner_disks: &[PlannerDisk]) -> Vec<ConsentDisk> {
    let mut raws: Vec<String> = pool.disks.to_vec();
    raws.sort();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in raws {
        let key = canonical_disk_key(&raw);
        if !seen.insert(key.clone()) {
            continue;
        }
        let found = planner_disks.iter().find(|disk| {
            disk.device_path == raw
                || disk.device_path == key
                || canonical_disk_key(&disk.device_path) == key
        });
        out.push(match found {
            Some(disk) => ConsentDisk {
                device: raw,
                serial: disk.serial.clone(),
                size: disk.size,
            },
            None => ConsentDisk {
                device: raw,
                serial: String::new(),
                size: 0,
            },
        });
    }
    out.sort_by(|a, b| a.device.cmp(&b.device));
    out
}

fn existing_pools_payload(live: &LiveCluster, planner_disks: &[PlannerDisk]) -> Vec<ConsentPool> {
    let mut pools: Vec<ConsentPool> = live
        .pools
        .iter()
        .map(|pool| {
            let kind = pool
                .disks
                .iter()
                .find_map(|raw| {
                    let key = canonical_disk_key(raw);
                    planner_disks
                        .iter()
                        .find(|d| {
                            d.device_path == *raw || canonical_disk_key(&d.device_path) == key
                        })
                        .map(|d| d.kind.clone())
                })
                .unwrap_or_default();
            ConsentPool {
                name: pool.name.clone(),
                topology: pool.topology.clone(),
                kind,
                usable_bytes: 0,
                tolerated_failures: 0,
                disks: existing_pool_disks(pool, planner_disks),
            }
        })
        .collect();
    pools.sort_by(|a, b| a.name.cmp(&b.name));
    pools
}

fn create_consent_payload(
    plan_id: &str,
    pool_name: &str,
    start_fresh: bool,
    plan: &StoragePlan,
    live: &LiveCluster,
    planner_disks: &[PlannerDisk],
    issued_at: i64,
) -> ConsentPayload {
    ConsentPayload {
        version: CONSENT_TOKEN_VERSION,
        action: "create".to_string(),
        plan: plan_id.to_string(),
        pool_name: pool_name.to_string(),
        pools: plan
            .pools
            .iter()
            .map(|pool| ConsentPool {
                name: pool.name.clone(),
                topology: pool.topology.clone(),
                kind: pool.kind.clone(),
                usable_bytes: pool.usable_bytes,
                tolerated_failures: pool.tolerated_failures,
                disks: pool
                    .disks
                    .iter()
                    .map(|disk| ConsentDisk {
                        device: disk.device.clone(),
                        serial: disk.serial.clone(),
                        size: disk.size,
                    })
                    .collect(),
            })
            .collect(),
        start_fresh,
        existing_pools: existing_pools_payload(live, planner_disks),
        issued_at,
    }
}

fn importable_disks(
    pool: &crate::agent::ImportablePool,
    planner_disks: &[PlannerDisk],
) -> Vec<ConsentDisk> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in &pool.disks {
        let key = canonical_disk_key(raw);
        if !seen.insert(key.clone()) {
            continue;
        }
        let found = planner_disks.iter().find(|disk| {
            disk.device_path == *raw
                || disk.device_path == key
                || canonical_disk_key(&disk.device_path) == key
        });
        out.push(match found {
            Some(disk) => ConsentDisk {
                device: raw.clone(),
                serial: disk.serial.clone(),
                size: disk.size,
            },
            None => ConsentDisk {
                device: raw.clone(),
                serial: String::new(),
                size: 0,
            },
        });
    }
    out.sort_by(|a, b| a.device.cmp(&b.device));
    out
}

fn import_consent_payload(
    pool: &crate::agent::ImportablePool,
    planner_disks: &[PlannerDisk],
    issued_at: i64,
) -> ConsentPayload {
    ConsentPayload {
        version: CONSENT_TOKEN_VERSION,
        action: "import".to_string(),
        plan: String::new(),
        pool_name: String::new(),
        pools: vec![ConsentPool {
            name: pool.name.clone(),
            topology: pool.topology.clone(),
            kind: String::new(),
            usable_bytes: 0,
            tolerated_failures: 0,
            disks: importable_disks(pool, planner_disks),
        }],
        start_fresh: false,
        existing_pools: Vec::new(),
        issued_at,
    }
}

/// Compare a freshly built payload with the token's payload, ignoring the
/// issue timestamp (which is validated separately by `ConsentSigner::verify`).
fn payload_matches(current: &ConsentPayload, expected: &ConsentPayload) -> bool {
    let mut current = current.clone();
    current.issued_at = expected.issued_at;
    current == *expected
}

/// Compare only the plan fields, ignoring both issue time and the bound
/// existing-pool set (used once a start-fresh job has begun destroying them or
/// after it created one of the planned pools).
fn plan_fields_match(current: &ConsentPayload, expected: &ConsentPayload) -> bool {
    let mut current = current.clone();
    current.issued_at = expected.issued_at;
    current.existing_pools = expected.existing_pools.clone();
    current == *expected
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PoolContents {
    pub datasets: Vec<String>,
    pub shares: Vec<String>,
    pub apps: Vec<String>,
    pub vms: Vec<String>,
}

/// Pure record-matching core for `PoolContents`; unit-tested directly.
fn contents_from_records(
    pool: &str,
    host_root: &str,
    datasets_records: &[crate::datasets::ManagedDataset],
    share_records: &[crate::shares::Share],
    app_records: &[crate::apps::Record],
    vm_records: &[naslos_vmd::model::VmSpec],
) -> PoolContents {
    let mut datasets: BTreeSet<String> = BTreeSet::new();
    let mut shares: BTreeSet<String> = BTreeSet::new();
    let mut apps: BTreeSet<String> = BTreeSet::new();
    let mut vms: BTreeSet<String> = BTreeSet::new();
    let in_pool = |name: &str| name == pool || name.starts_with(&format!("{pool}/"));
    let host_root = host_root.trim_end_matches('/');
    let pool_root = format!("{host_root}/{pool}");

    let in_host_pool = |path: &str| {
        let path = path.trim_end_matches('/');
        path == pool_root || path.starts_with(&format!("{pool_root}/"))
    };
    for share in share_records {
        if in_host_pool(&share.path) {
            shares.insert(share.name.clone());
        }
    }
    let pool_dataset_names: BTreeSet<String> = datasets_records
        .iter()
        .filter(|dataset| in_host_pool(&dataset.host_path))
        .map(|dataset| dataset.name.clone())
        .collect();
    for dataset in datasets_records {
        // Registry names are DNS labels; hostPath is the actual pool path.
        if in_host_pool(&dataset.host_path) || in_pool(&dataset.name) {
            datasets.insert(dataset.name.clone());
        }
    }
    for app in app_records {
        let mut uses_pool = false;
        for dataset in &app.datasets {
            // App records attach registry dataset labels; keep the path-prefix
            // fallback for legacy records that stored a full dataset path.
            if pool_dataset_names.contains(dataset) || in_pool(dataset) {
                uses_pool = true;
                datasets.insert(dataset.clone());
            }
        }
        if uses_pool || in_pool(&app.name) {
            apps.insert(app.name.clone());
        }
    }
    for vm in vm_records {
        if vm.pool == pool {
            vms.insert(vm.name.clone());
            datasets.insert(crate::virt::vm_dataset(pool, &vm.name));
        }
    }
    PoolContents {
        datasets: datasets.into_iter().collect(),
        shares: shares.into_iter().collect(),
        apps: apps.into_iter().collect(),
        vms: vms.into_iter().collect(),
    }
}

/// What the API's records know about a pool: registered datasets, app-attached
/// datasets, VM datasets, share names whose path is inside the pool, and app
/// names. An importable pool's ZFS datasets are not readable until it is
/// imported, so these records are the pre-import view.
fn pool_contents(state: &AppState, pool: &str) -> PoolContents {
    let host_root = state.node_settings.host_root();
    let shares = state
        .shares
        .lock()
        .map(|guard| guard.list())
        .unwrap_or_default();
    let datasets = state.datasets_registry.list();
    let apps = state
        .app_manager
        .as_ref()
        .map(|manager| manager.records())
        .unwrap_or_default();
    let vms = state.vms.list();
    contents_from_records(pool, host_root, &datasets, &shares, &apps, &vms)
}

// ---------------------------------------------------------------------------
// POST /api/setup/plan
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PlanRequest {
    #[serde(default)]
    pool_name: String,
    #[serde(default)]
    start_fresh: bool,
}

pub async fn setup_plan_post(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: PlanRequest = match super::zfs::read_json(body).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let pool_name = if req.pool_name.trim().is_empty() {
        CONFIGURED_POOL_DEFAULT.to_string()
    } else {
        req.pool_name.trim().to_string()
    };
    if !super::zfs::is_valid_pool_name(&pool_name) {
        return fail(
            StatusCode::BAD_REQUEST,
            format!(
                "invalid pool name {pool_name:?}: must start with a letter or digit and contain only letters, digits, '.', '_', ':' or '-'"
            ),
        );
    }
    let live = match gather_live(&state).await {
        Ok(live) => live,
        Err(err) => return fail_api(err),
    };
    let planner_disks = planner_input(&live);
    let options = planner_options(&pool_name, req.start_fresh, &live);
    let mut output = VolumeAdvisor::plan(&planner_disks, &options);
    let issued_at = Utc::now().timestamp();

    for (plan_id, plan) in output.plans.iter_mut() {
        let payload = create_consent_payload(
            plan_id,
            &pool_name,
            req.start_fresh,
            plan,
            &live,
            &planner_disks,
            issued_at,
        );
        match state.setup.signer.sign(&payload) {
            Ok(token) => plan.consent_token = Some(token),
            Err(e) => return fail(StatusCode::INTERNAL_SERVER_ERROR, e),
        }
    }
    let plans_value = match serde_json::to_value(&output.plans) {
        Ok(value) => value,
        Err(e) => return fail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let mut importable_pools: Vec<Value> = Vec::new();
    for pool in &live.importable {
        let payload = import_consent_payload(pool, &planner_disks, issued_at);
        let token = match state.setup.signer.sign(&payload) {
            Ok(token) => token,
            Err(e) => return fail(StatusCode::INTERNAL_SERVER_ERROR, e),
        };
        importable_pools.push(json!({
            "name": pool.name,
            "state": pool.state,
            "topology": pool.topology,
            "disks": pool.disks,
            "diskDetails": importable_disks(pool, &planner_disks),
            "contents": pool_contents(&state, &pool.name),
            "consentToken": token,
        }));
    }
    let existing_pools: Vec<Value> = live
        .pools
        .iter()
        .map(|pool| {
            json!({
                "name": pool.name,
                "health": pool.health,
                "topology": pool.topology,
                "disks": pool.disks,
                "contents": pool_contents(&state, &pool.name),
            })
        })
        .collect();

    json(
        StatusCode::OK,
        json!({
            "poolName": pool_name,
            "startFresh": req.start_fresh,
            "generatedAt": Utc::now().to_rfc3339(),
            "disks": output.disks,
            "groups": output.groups,
            "plans": plans_value,
            "unassigned": output.unassigned,
            "warnings": output.warnings,
            "importablePools": importable_pools,
            "existingPools": existing_pools,
            "existingPoolsPresent": !live.pools.is_empty(),
            "canCreate": live.pools.is_empty() || req.start_fresh,
        }),
    )
}

// ---------------------------------------------------------------------------
// POST /api/setup/apply
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ImportSelection {
    name: String,
    #[serde(default)]
    consent_token: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ApplyRequest {
    #[serde(default)]
    action: String,
    #[serde(default)]
    plan: String,
    #[serde(default)]
    pool_name: String,
    #[serde(default)]
    consent_token: String,
    #[serde(default)]
    erase_consent: Vec<String>,
    #[serde(default)]
    start_fresh: bool,
    #[serde(default)]
    confirm: String,
    #[serde(default)]
    import_pools: Vec<ImportSelection>,
    #[serde(default)]
    check_drives: bool,
}

struct PreparedCreate {
    consent: ConsentPayload,
    start_fresh: bool,
    /// The exact typed confirmation supplied for a start-fresh request; kept
    /// into the job so preflight re-checks it before any destruction.
    confirmation: String,
    check_drives: bool,
    erase_consent_serials: Vec<String>,
}

struct PreparedImportPool {
    name: String,
    consent: ConsentPayload,
}

struct PreparedImport {
    pools: Vec<PreparedImportPool>,
    check_drives: bool,
}

enum PreparedApply {
    Create(PreparedCreate),
    Import(PreparedImport),
}

impl PreparedApply {
    fn action(&self) -> &'static str {
        match self {
            PreparedApply::Create(_) => "create",
            PreparedApply::Import(_) => "import",
        }
    }

    fn pool_names(&self) -> Vec<String> {
        match self {
            PreparedApply::Create(prepared) => prepared
                .consent
                .pools
                .iter()
                .map(|pool| pool.name.clone())
                .collect(),
            PreparedApply::Import(prepared) => prepared
                .pools
                .iter()
                .map(|pool| pool.name.clone())
                .collect(),
        }
    }

    fn check_drives(&self) -> bool {
        match self {
            PreparedApply::Create(prepared) => prepared.check_drives,
            PreparedApply::Import(prepared) => prepared.check_drives,
        }
    }

    fn base_steps(&self) -> Vec<(String, String)> {
        let mut steps = vec![("preflight".to_string(), "Verify disks and plan".to_string())];
        if self.check_drives() {
            steps.push((
                "drive-check".to_string(),
                "Run SMART short tests".to_string(),
            ));
            steps.push((
                "revalidate".to_string(),
                "Re-verify plan and disks".to_string(),
            ));
        }
        steps
    }
}

struct PlanSnapshot {
    live: LiveCluster,
    planner_disks: Vec<PlannerDisk>,
    output: PlannerOutput,
    payload: ConsentPayload,
}

async fn current_plan(
    state: &AppState,
    pool_name: &str,
    start_fresh: bool,
    plan_id: &str,
    issued_at: i64,
) -> Result<PlanSnapshot, ApiErr> {
    let live = gather_live(state).await?;
    let planner_disks = planner_input(&live);
    let options = planner_options(pool_name, start_fresh, &live);
    let output = VolumeAdvisor::plan(&planner_disks, &options);
    let plan = output.plans.get(plan_id).cloned().ok_or_else(|| {
        ApiErr::new(
            StatusCode::CONFLICT,
            format!(
                "plan {plan_id:?} is not available for the current disks; re-run POST /api/setup/plan"
            ),
        )
    })?;
    let payload = create_consent_payload(
        plan_id,
        pool_name,
        start_fresh,
        &plan,
        &live,
        &planner_disks,
        issued_at,
    );
    Ok(PlanSnapshot {
        live,
        planner_disks,
        output,
        payload,
    })
}

fn disk_change_error(expected: &ConsentPayload, live_disks: &[PlannerDiskView]) -> Option<String> {
    let map: HashMap<&str, &PlannerDiskView> = live_disks
        .iter()
        .map(|view| (view.device.as_str(), view))
        .collect();
    for pool in &expected.pools {
        for disk in &pool.disks {
            let Some(view) = map.get(disk.device.as_str()) else {
                return Some(format!(
                    "disk {} is no longer present; re-run POST /api/setup/plan",
                    disk.device
                ));
            };
            if view.serial != disk.serial {
                return Some(format!(
                    "disk {} serial changed since planning (planned {:?}, found {:?}); re-run POST /api/setup/plan",
                    disk.device, disk.serial, view.serial
                ));
            }
            if view.size != disk.size {
                return Some(format!(
                    "disk {} size changed since planning (planned {} bytes, found {} bytes); re-run POST /api/setup/plan",
                    disk.device, disk.size, view.size
                ));
            }
            if !view.assigned {
                return Some(format!(
                    "disk {} is no longer available ({}); re-run POST /api/setup/plan",
                    disk.device,
                    view.reason
                        .clone()
                        .unwrap_or_else(|| "not usable".to_string())
                ));
            }
        }
    }
    None
}

fn bound_existing_member(expected: &ConsentPayload, device: &str) -> bool {
    let key = canonical_disk_key(device);
    expected.existing_pools.iter().any(|pool| {
        pool.disks
            .iter()
            .any(|disk| canonical_disk_key(&disk.device) == key)
    })
}

fn check_erase_consent(
    expected: &ConsentPayload,
    planner_disks: &[PlannerDisk],
    consent: &[String],
    start_fresh: bool,
    skip_pools: &[String],
) -> Result<(), String> {
    let map: HashMap<&str, &PlannerDisk> = planner_disks
        .iter()
        .map(|disk| (disk.device_path.as_str(), disk))
        .collect();
    let consented: HashSet<&str> = consent
        .iter()
        .map(|serial| serial.trim())
        .filter(|serial| !serial.is_empty())
        .collect();
    for pool in &expected.pools {
        if skip_pools.contains(&pool.name) {
            continue;
        }
        for disk in &pool.disks {
            let Some(pd) = map.get(disk.device.as_str()) else {
                continue;
            };
            let in_bound_pool = bound_existing_member(expected, &disk.device);
            let in_pool_now = pd.in_pool.is_some();
            let data = !pd.signatures.is_empty() || (start_fresh && (in_pool_now || in_bound_pool));
            if !data {
                continue;
            }
            if disk.serial.trim().is_empty() {
                return Err(format!(
                    "disk {} contains data but has no serial; it cannot be erased with explicit consent",
                    disk.device
                ));
            }
            if !consented.contains(disk.serial.trim()) {
                let detail = if pd.signatures.is_empty() {
                    "member of an existing pool".to_string()
                } else {
                    format!("signatures: {}", pd.signatures.join(", "))
                };
                return Err(format!(
                    "disk {} contains data ({detail}) and the erase consent does not name its serial {}; add it to eraseConsent",
                    disk.device, disk.serial
                ));
            }
        }
    }
    Ok(())
}

fn import_change_message(
    name: &str,
    expected: &ConsentPayload,
    current: &ConsentPayload,
) -> String {
    let exp_disks = expected
        .pools
        .first()
        .map(|pool| pool.disks.as_slice())
        .unwrap_or(&[]);
    let cur_disks = current
        .pools
        .first()
        .map(|pool| pool.disks.as_slice())
        .unwrap_or(&[]);
    for expected_disk in exp_disks {
        match cur_disks
            .iter()
            .find(|disk| disk.device == expected_disk.device)
        {
            None => {
                return format!(
                    "disk {} of pool {name:?} is no longer in the importable pool; re-run POST /api/setup/plan",
                    expected_disk.device
                )
            }
            Some(current_disk) if current_disk.serial != expected_disk.serial => {
                return format!(
                    "disk {} serial changed since planning (planned {:?}, found {:?}); re-run POST /api/setup/plan",
                    expected_disk.device, expected_disk.serial, current_disk.serial
                )
            }
            Some(current_disk) if current_disk.size != expected_disk.size => {
                return format!(
                    "disk {} size changed since planning; re-run POST /api/setup/plan",
                    expected_disk.device
                )
            }
            _ => {}
        }
    }
    format!("pool {name:?} changed since planning; re-run POST /api/setup/plan")
}

fn exact_start_fresh_confirmation(confirm: &str) -> bool {
    confirm == START_FRESH_CONFIRMATION
}

async fn prepare_create(state: &AppState, req: &ApplyRequest) -> Result<PreparedCreate, ApiErr> {
    let plan_id = req.plan.trim().to_ascii_lowercase();
    if !matches!(
        plan_id.as_str(),
        PLAN_MOST_SPACE | PLAN_BALANCED | PLAN_MOST_PROTECTION
    ) {
        return Err(ApiErr::new(
            StatusCode::BAD_REQUEST,
            format!(
                "plan must be one of {:?}, {:?} or {:?}",
                PLAN_MOST_SPACE, PLAN_BALANCED, PLAN_MOST_PROTECTION
            ),
        ));
    }
    let pool_name = req.pool_name.trim().to_string();
    if pool_name.is_empty() {
        return Err(ApiErr::new(
            StatusCode::BAD_REQUEST,
            "poolName is required (use the value returned by POST /api/setup/plan)".to_string(),
        ));
    }
    if !super::zfs::is_valid_pool_name(&pool_name) {
        return Err(ApiErr::new(
            StatusCode::BAD_REQUEST,
            format!(
                "invalid pool name {pool_name:?}: must start with a letter or digit and contain only letters, digits, '.', '_', ':' or '-'"
            ),
        ));
    }
    if req.consent_token.trim().is_empty() {
        return Err(ApiErr::new(
            StatusCode::BAD_REQUEST,
            "consentToken is required (get one from POST /api/setup/plan)".to_string(),
        ));
    }
    let decoded = state
        .setup
        .signer
        .verify(&req.consent_token)
        .map_err(|e| ApiErr::coded(StatusCode::BAD_REQUEST, e, "consent_token_stale"))?;
    if decoded.action != "create" {
        return Err(ApiErr::new(
            StatusCode::CONFLICT,
            "the consent token is for a different action; re-run POST /api/setup/plan".to_string(),
        ));
    }
    if decoded.plan != plan_id {
        return Err(ApiErr::new(
            StatusCode::CONFLICT,
            "the plan changed since it was computed; re-run POST /api/setup/plan".to_string(),
        ));
    }
    if decoded.pool_name != pool_name {
        return Err(ApiErr::new(
            StatusCode::CONFLICT,
            "the pool name changed since planning; re-run POST /api/setup/plan".to_string(),
        ));
    }
    if decoded.start_fresh != req.start_fresh {
        return Err(ApiErr::new(
            StatusCode::CONFLICT,
            "startFresh changed since planning; re-run POST /api/setup/plan".to_string(),
        ));
    }
    // The typed confirmation is part of start-fresh itself, regardless of
    // whether a pool exists at this instant: a pool appearing before preflight
    // must never be destroyed through a request that never confirmed it.
    if req.start_fresh && !exact_start_fresh_confirmation(&req.confirm) {
        return Err(ApiErr::new(
            StatusCode::BAD_REQUEST,
            format!("startFresh requires confirm set to exactly {START_FRESH_CONFIRMATION:?}"),
        ));
    }
    let snapshot = current_plan(
        state,
        &pool_name,
        req.start_fresh,
        &plan_id,
        decoded.issued_at,
    )
    .await?;
    if let Some(message) = disk_change_error(&decoded, &snapshot.output.disks) {
        return Err(ApiErr::new(StatusCode::CONFLICT, message));
    }
    if !payload_matches(&snapshot.payload, &decoded) {
        if plan_fields_match(&snapshot.payload, &decoded) {
            return Err(ApiErr::new(
                StatusCode::CONFLICT,
                "the set or membership of existing pools changed since planning; re-run POST /api/setup/plan".to_string(),
            ));
        }
        return Err(ApiErr::new(
            StatusCode::CONFLICT,
            "the plan changed since it was computed; re-run POST /api/setup/plan".to_string(),
        ));
    }
    let existing_pool_names: Vec<String> = snapshot
        .live
        .pools
        .iter()
        .map(|pool| pool.name.clone())
        .collect();
    if !existing_pool_names.is_empty() && !req.start_fresh {
        return Err(ApiErr::new(
            StatusCode::CONFLICT,
            format!(
                "a pool already exists ({}); a new pool can only be created while no pool exists (or with an explicit start-fresh plan and typed confirmation)",
                existing_pool_names.join(", ")
            ),
        ));
    }
    check_erase_consent(
        &decoded,
        &snapshot.planner_disks,
        &req.erase_consent,
        req.start_fresh,
        &[],
    )
    .map_err(|message| ApiErr::new(StatusCode::CONFLICT, message))?;

    Ok(PreparedCreate {
        consent: decoded,
        start_fresh: req.start_fresh,
        confirmation: req.confirm.clone(),
        check_drives: req.check_drives,
        erase_consent_serials: req
            .erase_consent
            .iter()
            .map(|serial| serial.trim().to_string())
            .filter(|serial| !serial.is_empty())
            .collect(),
    })
}

async fn prepare_import(state: &AppState, req: &ApplyRequest) -> Result<PreparedImport, ApiErr> {
    if req.import_pools.is_empty() {
        return Err(ApiErr::new(
            StatusCode::BAD_REQUEST,
            "importPools must name at least one importable pool".to_string(),
        ));
    }
    let live = gather_live(state).await?;
    let planner_disks = planner_input(&live);
    let importable_by_name: HashMap<&str, &crate::agent::ImportablePool> = live
        .importable
        .iter()
        .map(|pool| (pool.name.as_str(), pool))
        .collect();
    let active_names: HashSet<&str> = live.pools.iter().map(|pool| pool.name.as_str()).collect();
    let mut seen_names = HashSet::new();
    let mut pools: Vec<PreparedImportPool> = Vec::new();
    for selection in &req.import_pools {
        let name = selection.name.trim().to_string();
        if name.is_empty() || !super::zfs::is_valid_pool_name(&name) {
            return Err(ApiErr::new(
                StatusCode::BAD_REQUEST,
                format!("invalid importable pool name {name:?}"),
            ));
        }
        if !seen_names.insert(name.clone()) {
            return Err(ApiErr::new(
                StatusCode::BAD_REQUEST,
                format!("pool {name:?} was selected twice"),
            ));
        }
        if selection.consent_token.trim().is_empty() {
            return Err(ApiErr::new(
                StatusCode::BAD_REQUEST,
                format!(
                    "a consentToken is required for pool {name:?} (get it from POST /api/setup/plan)"
                ),
            ));
        }
        let decoded = state
            .setup
            .signer
            .verify(&selection.consent_token)
            .map_err(|e| ApiErr::coded(StatusCode::BAD_REQUEST, e, "consent_token_stale"))?;
        if decoded.action != "import" {
            return Err(ApiErr::new(
                StatusCode::CONFLICT,
                "the consent token is for a different action; re-run POST /api/setup/plan"
                    .to_string(),
            ));
        }
        if decoded.pools.len() != 1 || decoded.pools[0].name != name {
            return Err(ApiErr::new(
                StatusCode::CONFLICT,
                "the import plan changed since it was computed; re-run POST /api/setup/plan"
                    .to_string(),
            ));
        }
        let Some(pool) = importable_by_name.get(name.as_str()) else {
            if active_names.contains(name.as_str()) {
                return Err(ApiErr::new(
                    StatusCode::CONFLICT,
                    format!(
                        "pool {name:?} is already active; existing pools are never modified by import"
                    ),
                ));
            }
            return Err(ApiErr::new(
                StatusCode::CONFLICT,
                format!(
                    "pool {name:?} is no longer available for import; re-run POST /api/setup/plan"
                ),
            ));
        };
        let current = import_consent_payload(pool, &planner_disks, decoded.issued_at);
        if !payload_matches(&current, &decoded) {
            return Err(ApiErr::new(
                StatusCode::CONFLICT,
                import_change_message(&name, &decoded, &current),
            ));
        }
        pools.push(PreparedImportPool {
            name,
            consent: decoded,
        });
    }
    Ok(PreparedImport {
        pools,
        check_drives: req.check_drives,
    })
}

async fn prepare_apply(state: &AppState, req: ApplyRequest) -> Result<PreparedApply, ApiErr> {
    match req.action.trim().to_ascii_lowercase().as_str() {
        "create" => prepare_create(state, &req).await.map(PreparedApply::Create),
        "import" => prepare_import(state, &req).await.map(PreparedApply::Import),
        other => Err(ApiErr::new(
            StatusCode::BAD_REQUEST,
            format!("action must be \"create\" or \"import\", got {other:?}"),
        )),
    }
}

pub async fn setup_apply_post(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: ApplyRequest = match super::zfs::read_json(body).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let prepared = match prepare_apply(&state, req).await {
        Ok(prepared) => prepared,
        Err(err) => return fail_api(err),
    };
    let job = Arc::new(SetupJob::new(
        prepared.action(),
        prepared.pool_names(),
        prepared.base_steps(),
    ));
    if let Err(running) = state.setup.jobs.add_if_idle(job.clone()) {
        return fail_coded(
            StatusCode::CONFLICT,
            "setup_job_running",
            format!(
                "a storage setup job is already running ({}); wait for it to finish",
                running.id
            ),
        );
    }
    let job_id = job.id();
    let snapshot = job.snapshot();
    tokio::spawn(run_setup_job(state.clone(), job, prepared));
    json(
        StatusCode::ACCEPTED,
        json!({ "jobId": job_id, "job": snapshot }),
    )
}

pub async fn setup_jobs_get(State(state): State<Arc<AppState>>) -> Response {
    json(StatusCode::OK, json!({ "jobs": state.setup.jobs.list() }))
}

pub async fn setup_job_detail_get(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    match state.setup.jobs.get(&id) {
        Some(job) => json(
            StatusCode::OK,
            serde_json::to_value(job.snapshot()).unwrap_or_default(),
        ),
        None => fail(StatusCode::NOT_FOUND, format!("job {id:?} not found")),
    }
}

// ---------------------------------------------------------------------------
// Background job execution
// ---------------------------------------------------------------------------

#[derive(Default)]
struct JobProgress {
    destroyed_pools: Vec<String>,
    created_pools: Vec<String>,
    imported_pools: Vec<String>,
}

struct PreflightCreate {
    existing_pools: Vec<ConsentPool>,
    pending_pools: Vec<ConsentPool>,
}

fn canonical_set<'a>(devices: impl Iterator<Item = &'a str>) -> BTreeSet<String> {
    devices.map(canonical_disk_key).collect()
}

fn verify_live_pool(
    pool: &Pool,
    expected: &ConsentPool,
    planner_disks: &[PlannerDisk],
    role: &str,
) -> Result<(), String> {
    if pool.topology != expected.topology {
        return Err(format!(
            "{role} {:?} topology changed since planning (planned {:?}, found {:?}); re-run POST /api/setup/plan",
            pool.name, expected.topology, pool.topology
        ));
    }
    let live_keys = canonical_set(pool.disks.iter().map(String::as_str));
    let expected_keys = canonical_set(expected.disks.iter().map(|disk| disk.device.as_str()));
    if live_keys != expected_keys {
        return Err(format!(
            "the disks of {role} {:?} changed since planning; re-run POST /api/setup/plan",
            pool.name
        ));
    }
    for disk in &expected.disks {
        let key = canonical_disk_key(&disk.device);
        let found = planner_disks
            .iter()
            .find(|d| d.device_path == disk.device || canonical_disk_key(&d.device_path) == key);
        match found {
            Some(found) => {
                if found.serial != disk.serial {
                    return Err(format!(
                        "disk {} of {role} {:?} serial changed since planning (planned {:?}, found {:?}); re-run POST /api/setup/plan",
                        disk.device, pool.name, disk.serial, found.serial
                    ));
                }
                if found.size != disk.size {
                    return Err(format!(
                        "disk {} of {role} {:?} size changed since planning; re-run POST /api/setup/plan",
                        disk.device, pool.name
                    ));
                }
            }
            None => {
                // A pool member that was not a discovered block device at
                // planning (for example a file-backed pool in a drill) has no
                // bound serial; its device membership is still checked above.
                if !disk.serial.is_empty() || disk.size != 0 {
                    return Err(format!(
                        "disk {} of {role} {:?} is no longer present; re-run POST /api/setup/plan",
                        disk.device, pool.name
                    ));
                }
            }
        }
    }
    Ok(())
}

/// The live pool set must be exactly the bound existing pools not yet
/// destroyed plus the plan pools already created by this job. Any extra,
/// missing or changed pool aborts (D11 and FR-SETUP-04/05).
fn validate_pool_sets(
    decoded: &ConsentPayload,
    live: &LiveCluster,
    planner_disks: &[PlannerDisk],
    progress: &JobProgress,
) -> Result<(), String> {
    let remaining_existing: Vec<&ConsentPool> = decoded
        .existing_pools
        .iter()
        .filter(|pool| !progress.destroyed_pools.contains(&pool.name))
        .collect();
    let created: Vec<&ConsentPool> = decoded
        .pools
        .iter()
        .filter(|pool| progress.created_pools.contains(&pool.name))
        .collect();
    for pool in &live.pools {
        if let Some(expected) = remaining_existing.iter().find(|p| p.name == pool.name) {
            verify_live_pool(pool, expected, planner_disks, "existing pool")?;
            continue;
        }
        if let Some(expected) = created.iter().find(|p| p.name == pool.name) {
            verify_live_pool(pool, expected, planner_disks, "created pool")?;
            continue;
        }
        return Err(format!(
            "the pool set changed since planning (unexpected pool {:?}); re-run POST /api/setup/plan",
            pool.name
        ));
    }
    for expected in &remaining_existing {
        if !live.pools.iter().any(|pool| pool.name == expected.name) {
            return Err(format!(
                "existing pool {:?} changed or disappeared since planning; re-run POST /api/setup/plan",
                expected.name
            ));
        }
    }
    for expected in &created {
        if !live.pools.iter().any(|pool| pool.name == expected.name) {
            return Err(format!(
                "created pool {:?} is no longer present; re-run POST /api/setup/plan",
                expected.name
            ));
        }
    }
    Ok(())
}

fn validate_plan_disks_for_preflight(
    prepared: &PreparedCreate,
    live: &LiveCluster,
    planner_disks: &[PlannerDisk],
    progress: &JobProgress,
) -> Result<(), String> {
    let decoded = &prepared.consent;
    let map: HashMap<&str, &PlannerDisk> = planner_disks
        .iter()
        .map(|disk| (disk.device_path.as_str(), disk))
        .collect();
    let bound_existing_names: HashSet<&str> = decoded
        .existing_pools
        .iter()
        .map(|pool| pool.name.as_str())
        .collect();
    for pool in &decoded.pools {
        let created = progress.created_pools.contains(&pool.name);
        for disk in &pool.disks {
            let Some(pd) = map.get(disk.device.as_str()) else {
                return Err(format!(
                    "disk {} is no longer present; re-run POST /api/setup/plan",
                    disk.device
                ));
            };
            if pd.is_system_disk {
                return Err(format!(
                    "disk {} is now the system disk; re-run POST /api/setup/plan",
                    disk.device
                ));
            }
            if pd.serial != disk.serial {
                return Err(format!(
                    "disk {} serial changed since planning (planned {:?}, found {:?}); re-run POST /api/setup/plan",
                    disk.device, disk.serial, pd.serial
                ));
            }
            if pd.size != disk.size {
                return Err(format!(
                    "disk {} size changed since planning (planned {} bytes, found {} bytes); re-run POST /api/setup/plan",
                    disk.device, disk.size, pd.size
                ));
            }
            if created {
                continue;
            }
            if pd.kind != pool.kind {
                return Err(format!(
                    "disk {} kind changed since planning (planned {:?}, found {:?}); re-run POST /api/setup/plan",
                    disk.device, pool.kind, pd.kind
                ));
            }
            if let Some(importable) = pd.importable_pool.as_ref() {
                return Err(format!(
                    "disk {} belongs to importable pool {importable:?}; re-run POST /api/setup/plan",
                    disk.device
                ));
            }
            if let Some(owner) = pd.in_pool.as_deref() {
                let allowed = prepared.start_fresh && bound_existing_names.contains(owner);
                if !allowed {
                    return Err(format!(
                        "disk {} now belongs to pool {owner:?}; re-run POST /api/setup/plan",
                        disk.device
                    ));
                }
            }
            let has_zfs = pd
                .signatures
                .iter()
                .any(|sig| sig == "zfs" || sig == "zfs_member");
            if has_zfs {
                let allowed_before_destroy = prepared.start_fresh
                    && pd
                        .in_pool
                        .as_deref()
                        .is_some_and(|owner| bound_existing_names.contains(owner));
                let bound_member = bound_existing_member(decoded, &disk.device);
                let key = canonical_disk_key(&disk.device);
                let allowed_after_destroy = prepared.start_fresh
                    && bound_member
                    && decoded.existing_pools.iter().any(|p| {
                        progress.destroyed_pools.contains(&p.name)
                            && p.disks.iter().any(|d| canonical_disk_key(&d.device) == key)
                    })
                    && prepared
                        .erase_consent_serials
                        .iter()
                        .any(|serial| serial == disk.serial.trim());
                if !(allowed_before_destroy || allowed_after_destroy) {
                    return Err(format!(
                        "disk {} holds a ZFS pool label that this plan does not destroy; re-run POST /api/setup/plan",
                        disk.device
                    ));
                }
            }
        }
    }
    // Also make sure nothing outside the bound plan gained an eligible view
    // (a new free disk would change the plan).
    let known_devices: HashSet<&str> = decoded
        .pools
        .iter()
        .flat_map(|pool| pool.disks.iter().map(|disk| disk.device.as_str()))
        .collect();
    let options = planner_options(&decoded.pool_name, prepared.start_fresh, live);
    let output = VolumeAdvisor::plan(planner_disks, &options);
    for view in &output.disks {
        if view.assigned && !known_devices.contains(view.device.as_str()) {
            return Err(format!(
                "disk {} is newly available since planning; re-run POST /api/setup/plan",
                view.device
            ));
        }
    }
    check_erase_consent(
        decoded,
        planner_disks,
        &prepared.erase_consent_serials,
        prepared.start_fresh,
        &progress.created_pools,
    )?;
    Ok(())
}

async fn preflight_create(
    state: &AppState,
    prepared: &PreparedCreate,
    progress: &JobProgress,
) -> Result<PreflightCreate, String> {
    let live = gather_live(state).await.map_err(|err| err.message)?;
    let planner_disks = planner_input(&live);
    let decoded = &prepared.consent;
    // Check the bound pool set (D11) first so a pool appearing/changing gets a
    // clear pool-set error even if it also makes the plan unavailable.
    validate_pool_sets(decoded, &live, &planner_disks, progress)?;
    let full_compare = progress.destroyed_pools.is_empty() && progress.created_pools.is_empty();
    if full_compare {
        let options = planner_options(&decoded.pool_name, prepared.start_fresh, &live);
        let output = VolumeAdvisor::plan(&planner_disks, &options);
        let plan = output.plans.get(&decoded.plan).cloned().ok_or_else(|| {
            format!(
                "plan {:?} is no longer available for the current disks; re-run POST /api/setup/plan",
                decoded.plan
            )
        })?;
        let current = create_consent_payload(
            &decoded.plan,
            &decoded.pool_name,
            prepared.start_fresh,
            &plan,
            &live,
            &planner_disks,
            decoded.issued_at,
        );
        if let Some(message) = disk_change_error(decoded, &output.disks) {
            return Err(message);
        }
        if !payload_matches(&current, decoded) {
            if plan_fields_match(&current, decoded) {
                return Err(
                    "the set or membership of existing pools changed since planning; re-run POST /api/setup/plan"
                        .to_string(),
                );
            }
            return Err(
                "the plan changed since it was computed; re-run POST /api/setup/plan".to_string(),
            );
        }
    }
    if prepared.start_fresh && !exact_start_fresh_confirmation(&prepared.confirmation) {
        return Err(format!(
            "startFresh requires confirm set to exactly {START_FRESH_CONFIRMATION:?}"
        ));
    }
    validate_plan_disks_for_preflight(prepared, &live, &planner_disks, progress)?;
    let existing_pools: Vec<ConsentPool> = decoded
        .existing_pools
        .iter()
        .filter(|pool| !progress.destroyed_pools.contains(&pool.name))
        .cloned()
        .collect();
    let pending_pools: Vec<ConsentPool> = decoded
        .pools
        .iter()
        .filter(|pool| !progress.created_pools.contains(&pool.name))
        .cloned()
        .collect();
    Ok(PreflightCreate {
        existing_pools,
        pending_pools,
    })
}

async fn run_setup_job(state: Arc<AppState>, job: Arc<SetupJob>, prepared: PreparedApply) {
    let result = match &prepared {
        PreparedApply::Create(prepared) => run_create_job(&state, &job, prepared).await,
        PreparedApply::Import(prepared) => run_import_job(&state, &job, prepared).await,
    };
    match result {
        Ok(()) => job.finish_success(),
        Err(error) => {
            job.finish_failed(&error);
            let subject = job.snapshot().pool_names.join(", ");
            state
                .notify_job_failure("storage setup", &subject, &error)
                .await;
        }
    }
    // A job that was exempt from the 20-finished cap while running is now
    // eligible for pruning, so the list never exposes 21 finished jobs.
    state.setup.jobs.prune();
}

async fn run_create_job(
    state: &AppState,
    job: &SetupJob,
    prepared: &PreparedCreate,
) -> Result<(), String> {
    let mut progress = JobProgress::default();
    job.begin_step("preflight");
    let preflight = match preflight_create(state, prepared, &progress).await {
        Ok(preflight) => preflight,
        Err(error) => {
            job.fail_step("preflight", &error);
            return Err(error);
        }
    };
    job.complete_step("preflight", "plan and disks unchanged", false);

    // Derive the destructive steps from the preflight-validated snapshot.
    let mut derived: Vec<(String, String)> = Vec::new();
    if prepared.start_fresh && !preflight.existing_pools.is_empty() {
        derived.push((
            "destroy-existing".to_string(),
            "Destroy existing pools".to_string(),
        ));
    }
    for pool in &preflight.pending_pools {
        derived.push((
            format!("create-pool:{}", pool.name),
            format!("Create pool {}", pool.name),
        ));
    }
    job.append_steps(derived);

    if prepared.check_drives {
        job.begin_step("drive-check");
        let devices: Vec<String> = prepared
            .consent
            .pools
            .iter()
            .flat_map(|pool| pool.disks.iter().map(|disk| disk.device.clone()))
            .collect();
        let summary = match run_drive_checks(state, &devices).await {
            Ok(summary) => summary,
            Err(error) => {
                job.fail_step("drive-check", &error);
                return Err(error);
            }
        };
        let skipped = summary.starts_with("skipped") && !summary.contains("passed");
        job.complete_step("drive-check", summary, skipped);

        job.begin_step("revalidate");
        match preflight_create(state, prepared, &progress).await {
            Ok(_) => job.complete_step("revalidate", "plan and disks unchanged", false),
            Err(error) => {
                job.fail_step("revalidate", &error);
                return Err(error);
            }
        }
    }

    if prepared.start_fresh && !preflight.existing_pools.is_empty() {
        job.begin_step("destroy-existing");
        let mut destroyed = Vec::new();
        let targets: Vec<String> = prepared
            .consent
            .existing_pools
            .iter()
            .map(|pool| pool.name.clone())
            .collect();
        for target in targets {
            // Re-run full preflight immediately before every destructive call:
            // the confirmation, plan, pool set and memberships are rechecked.
            let current = match preflight_create(state, prepared, &progress).await {
                Ok(current) => current,
                Err(error) => {
                    job.fail_step("destroy-existing", &error);
                    return Err(error);
                }
            };
            if !current
                .existing_pools
                .iter()
                .any(|pool| pool.name == target)
            {
                let error = format!(
                    "existing pool {target:?} is no longer bound by the plan; re-run POST /api/setup/plan"
                );
                job.fail_step("destroy-existing", &error);
                return Err(error);
            }
            let client = state
                .agent
                .as_ref()
                .ok_or_else(|| "agent client not configured".to_string())?;
            if let Err((_, message)) =
                super::files::quiesce_pair(state, &target, "pool-destroy").await
            {
                let message = format!(
                    "quiescing the file broker before destroying pool {target:?}: {message}"
                );
                job.fail_step("destroy-existing", &message);
                return Err(message);
            }
            let destroy_result = client.delete_pool(&target, true).await;
            super::files::resume(state, &target, "pool-destroy").await;
            if let Err(error) = destroy_result {
                let (_, message) = super::zfs::agent_failure(&error);
                let message = format!("destroying existing pool {target:?}: {message}");
                job.fail_step("destroy-existing", &message);
                return Err(message);
            }
            progress.destroyed_pools.push(target.clone());
            destroyed.push(target);
        }
        job.complete_step(
            "destroy-existing",
            format!("destroyed {}", destroyed.join(", ")),
            false,
        );
    }

    let pending_names: Vec<String> = prepared
        .consent
        .pools
        .iter()
        .filter(|pool| !progress.created_pools.contains(&pool.name))
        .map(|pool| pool.name.clone())
        .collect();
    for name in pending_names {
        let step_id = format!("create-pool:{name}");
        job.begin_step(&step_id);
        // Immediate preflight and consent recheck before each pool create.
        let current = match preflight_create(state, prepared, &progress).await {
            Ok(current) => current,
            Err(error) => {
                job.fail_step(&step_id, &error);
                return Err(error);
            }
        };
        let Some(pool) = current
            .pending_pools
            .iter()
            .find(|pool| pool.name == name)
            .cloned()
        else {
            let error =
                format!("plan pool {name:?} is no longer pending; re-run POST /api/setup/plan");
            job.fail_step(&step_id, &error);
            return Err(error);
        };
        let disks: Vec<String> = pool.disks.iter().map(|disk| disk.device.clone()).collect();
        let wipe_confirmed: Vec<String> = pool
            .disks
            .iter()
            .filter(|disk| {
                prepared
                    .erase_consent_serials
                    .iter()
                    .any(|serial| serial == disk.serial.trim())
            })
            .map(|disk| disk.device.clone())
            .collect();
        // Restrict the destroyed-label allowance to the intersection of the
        // pools this job actually destroyed and the consented wipe devices.
        let destroyed_members: HashSet<String> = prepared
            .consent
            .existing_pools
            .iter()
            .filter(|p| progress.destroyed_pools.contains(&p.name))
            .flat_map(|p| p.disks.iter().map(|d| canonical_disk_key(&d.device)))
            .collect();
        let allow_destroyed_zfs_labels: Vec<String> = wipe_confirmed
            .iter()
            .filter(|device| destroyed_members.contains(&canonical_disk_key(device)))
            .cloned()
            .collect();
        let args = super::zfs::PoolCreateArgs {
            name: pool.name.clone(),
            topology: pool.topology.clone(),
            disks,
            cache: String::new(),
            options: HashMap::new(),
            wipe_confirmed,
            allow_destroyed_zfs_labels,
            expected_disks: pool.disks.clone(),
        };
        match super::zfs::create_pool_with_guards(state, &args).await {
            Ok(report) => {
                progress.created_pools.push(name.clone());
                if report.partial {
                    let warnings = report.warnings.join("; ");
                    job.complete_step(
                        &step_id,
                        format!("pool created with warnings: {warnings}"),
                        false,
                    );
                } else {
                    job.complete_step(&step_id, "pool created", false);
                }
            }
            Err((_, message)) => {
                job.fail_step(&step_id, &message);
                return Err(format!("creating pool {name:?}: {message}"));
            }
        }
    }
    Ok(())
}

async fn preflight_import(
    state: &AppState,
    prepared: &PreparedImport,
    progress: &JobProgress,
) -> Result<Vec<String>, String> {
    let live = gather_live(state).await.map_err(|err| err.message)?;
    let planner_disks = planner_input(&live);
    let importable_by_name: HashMap<&str, &crate::agent::ImportablePool> = live
        .importable
        .iter()
        .map(|pool| (pool.name.as_str(), pool))
        .collect();
    let mut devices = Vec::new();
    for pool in &prepared.pools {
        let expected = pool
            .consent
            .pools
            .first()
            .ok_or_else(|| format!("import token for {:?} has no pool", pool.name))?;
        if progress.imported_pools.contains(&pool.name) {
            let Some(live_pool) = live.pools.iter().find(|p| p.name == pool.name) else {
                return Err(format!(
                    "imported pool {:?} is no longer active; re-run POST /api/setup/plan",
                    pool.name
                ));
            };
            verify_live_pool(live_pool, expected, &planner_disks, "imported pool")?;
            continue;
        }
        if live.pools.iter().any(|p| p.name == pool.name) {
            return Err(format!(
                "pool {:?} is already active; existing pools are never modified by import",
                pool.name
            ));
        }
        let Some(live_pool) = importable_by_name.get(pool.name.as_str()) else {
            return Err(format!(
                "pool {:?} is no longer available for import; re-run POST /api/setup/plan",
                pool.name
            ));
        };
        let current = import_consent_payload(live_pool, &planner_disks, pool.consent.issued_at);
        if !payload_matches(&current, &pool.consent) {
            return Err(import_change_message(&pool.name, &pool.consent, &current));
        }
        if let Some(first) = current.pools.first() {
            devices.extend(first.disks.iter().map(|d| d.device.clone()));
        }
    }
    Ok(devices)
}

async fn run_import_job(
    state: &AppState,
    job: &SetupJob,
    prepared: &PreparedImport,
) -> Result<(), String> {
    let mut progress = JobProgress::default();
    job.begin_step("preflight");
    let devices = match preflight_import(state, prepared, &progress).await {
        Ok(devices) => devices,
        Err(error) => {
            job.fail_step("preflight", &error);
            return Err(error);
        }
    };
    job.complete_step("preflight", "importable pools unchanged", false);

    let derived: Vec<(String, String)> = prepared
        .pools
        .iter()
        .map(|pool| {
            (
                format!("import-pool:{}", pool.name),
                format!("Import pool {}", pool.name),
            )
        })
        .collect();
    job.append_steps(derived);

    if prepared.check_drives {
        job.begin_step("drive-check");
        let summary = match run_drive_checks(state, &devices).await {
            Ok(summary) => summary,
            Err(error) => {
                job.fail_step("drive-check", &error);
                return Err(error);
            }
        };
        let skipped = summary.starts_with("skipped") && !summary.contains("passed");
        job.complete_step("drive-check", summary, skipped);

        job.begin_step("revalidate");
        match preflight_import(state, prepared, &progress).await {
            Ok(_) => job.complete_step("revalidate", "importable pools unchanged", false),
            Err(error) => {
                job.fail_step("revalidate", &error);
                return Err(error);
            }
        }
    }

    for pool in &prepared.pools {
        if progress.imported_pools.contains(&pool.name) {
            continue;
        }
        let step_id = format!("import-pool:{}", pool.name);
        job.begin_step(&step_id);
        // Re-run the import preflight immediately before each import.
        match preflight_import(state, prepared, &progress).await {
            Ok(_) => {}
            Err(error) => {
                job.fail_step(&step_id, &error);
                return Err(error);
            }
        }
        let expected = pool.consent.pools.first();
        match super::zfs::import_pool_with_guards(state, &pool.name, false, "", expected).await {
            Ok(()) => {
                progress.imported_pools.push(pool.name.clone());
                job.complete_step(&step_id, "pool imported", false);
            }
            Err((_, message)) => {
                job.fail_step(&step_id, &message);
                return Err(format!("importing pool {:?}: {message}", pool.name));
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
struct LogEntryKey {
    kind: String,
    status: String,
    passed: bool,
    hours: Option<u64>,
    result: String,
}

fn log_entry_key(entry: &crate::agent::SelfTestEntry) -> LogEntryKey {
    LogEntryKey {
        kind: entry.kind.clone(),
        status: entry.status.clone(),
        passed: entry.passed,
        hours: entry.hours,
        result: entry.result.clone(),
    }
}

fn log_entry_counts(log: &crate::agent::SelfTestLog) -> HashMap<LogEntryKey, usize> {
    let mut counts = HashMap::new();
    for entry in &log.entries {
        *counts.entry(log_entry_key(entry)).or_insert(0) += 1;
    }
    counts
}

/// Interpret the log only when it shows a genuinely new terminal entry for
/// this run. `in_progress` always keeps waiting; a pre-existing entry (same
/// kind/status/hours/result, counted by multiplicity) is ignored; and if the
/// test completed before any in-progress poll was observed the scheduler's
/// START_GRACE applies so an instant stale read cannot be mistaken for the new
/// result (the same safety the P0-5 scheduler applies via `evaluate_pending`).
fn immediate_outcome(
    pending: &crate::smart_selftest_schedule::PendingTest,
    log: &crate::agent::SelfTestLog,
    pre_counts: &HashMap<LogEntryKey, usize>,
    saw_in_progress: bool,
    now: DateTime<Utc>,
) -> Option<crate::smart_selftest_schedule::Outcome> {
    if log.in_progress {
        return None;
    }
    let mut counts: HashMap<LogEntryKey, usize> = HashMap::new();
    let mut candidate: Option<&crate::agent::SelfTestEntry> = None;
    for entry in &log.entries {
        if entry.kind != pending.kind || entry.status == "in progress" {
            continue;
        }
        let key = log_entry_key(entry);
        let occurrence = counts.entry(key.clone()).or_insert(0);
        *occurrence += 1;
        let pre = pre_counts.get(&key).copied().unwrap_or(0);
        if *occurrence <= pre {
            continue;
        }
        if let (Some(entry_hours), Some(start_hours)) = (entry.hours, pending.start_hours) {
            if entry_hours < start_hours {
                continue;
            }
        }
        candidate = Some(entry);
        break;
    }
    let entry = candidate?;
    if !saw_in_progress && now - pending.started_at < crate::smart_selftest_schedule::START_GRACE {
        return None;
    }
    if entry.status == "completed"
        || entry.status.starts_with("aborted")
        || entry.status.starts_with("interrupted")
        || entry.status.contains("fatal")
    {
        return Some(crate::smart_selftest_schedule::Outcome {
            kind: pending.kind.clone(),
            status: entry.status.clone(),
            passed: entry.status == "completed" && entry.passed,
            hours: entry.hours,
            result: entry.result.clone(),
            finished_at: now,
        });
    }
    None
}

async fn run_drive_checks(state: &AppState, devices: &[String]) -> Result<String, String> {
    let mut unique: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for device in devices {
        let device = device.trim().to_string();
        if !device.is_empty() && seen.insert(device.clone()) {
            unique.push(device);
        }
    }
    if unique.is_empty() {
        return Ok("no disks to check".to_string());
    }
    let timeout_secs = std::env::var("SETUP_DRIVE_CHECK_TIMEOUT_SECONDS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(600);
    let poll_secs = std::env::var("SETUP_DRIVE_CHECK_POLL_SECONDS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(5);
    let agent = state
        .agent
        .as_ref()
        .ok_or_else(|| "agent client not configured".to_string())?;
    let mut checked = Vec::new();
    let mut skipped = Vec::new();
    for device in &unique {
        // Snapshot the log before starting so this run's entry is identified
        // by the difference, never by scanning stale same-hour entries.
        let pre_log = agent
            .self_test_log(device)
            .await
            .map_err(|e| format!("reading the SMART self-test log for {device} failed: {e}"))?;
        let pre_counts = log_entry_counts(&pre_log);
        let result = super::disks::start_selftest_now(state, device, SelfTestKind::Short, None)
            .await
            .map_err(|(status, message)| {
                format!(
                    "starting a SMART short test on {device} failed (HTTP {}): {message}",
                    status.as_u16()
                )
            })?;
        if !result.started {
            if result.skipped_standby {
                skipped.push(device.clone());
                continue;
            }
            return Err(format!(
                "the SMART short test on {device} did not start: {}",
                result.message
            ));
        }
        let pending = state
            .smart_selftests
            .get(device)
            .and_then(|entry| entry.pending)
            .ok_or_else(|| format!("the SMART short test on {device} lost its pending marker"))?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
        // The start path's post-start probe may already have observed the test
        // in progress; carry that into the immediate outcome check.
        let mut saw_in_progress = state
            .smart_selftests
            .get(device)
            .and_then(|entry| entry.pending_baseline)
            .is_some_and(|baseline| baseline.saw_in_progress);
        loop {
            let log = agent
                .self_test_log(device)
                .await
                .map_err(|e| format!("reading the SMART self-test log for {device} failed: {e}"))?;
            if log.in_progress {
                saw_in_progress = true;
            }
            if let Some(outcome) =
                immediate_outcome(&pending, &log, &pre_counts, saw_in_progress, Utc::now())
            {
                let _ = state.smart_selftests.update(device, |entry| {
                    entry.last_short = Some(outcome.clone());
                    entry.pending = None;
                    entry.pending_baseline = None;
                });
                if !outcome.passed {
                    let detail = if outcome.result.trim().is_empty() {
                        "no detail reported"
                    } else {
                        outcome.result.trim()
                    };
                    return Err(format!("the SMART short test on {device} failed: {detail}"));
                }
                checked.push(device.clone());
                break;
            }
            if std::time::Instant::now() >= deadline {
                let _ = state.smart_selftests.update(device, |entry| {
                    entry.pending = None;
                    entry.pending_baseline = None;
                });
                return Err(format!(
                    "the SMART short test on {device} did not finish within {timeout_secs}s"
                ));
            }
            tokio::time::sleep(std::time::Duration::from_secs(poll_secs)).await;
        }
    }
    let mut parts = Vec::new();
    if !checked.is_empty() {
        parts.push(format!("passed: {}", checked.join(", ")));
    }
    if !skipped.is_empty() {
        parts.push(format!("skipped (standby): {}", skipped.join(", ")));
    }
    Ok(parts.join("; "))
}

fn fail(status: StatusCode, message: impl Into<String>) -> Response {
    json(status, json!({ "error": message.into() }))
}

fn fail_coded(status: StatusCode, code: &'static str, message: impl Into<String>) -> Response {
    json(status, json!({ "error": message.into(), "code": code }))
}

fn fail_api(err: ApiErr) -> Response {
    match err.code {
        Some(code) => fail_coded(err.status, code, err.message),
        None => fail(err.status, err.message),
    }
}

fn setup_document(state: &AppState) -> serde_json::Value {
    serde_json::to_value(state.node_settings.setup()).unwrap_or_default()
}

/// `GET /api/setup/state` (baseline: any authenticated user).
pub async fn setup_state_get(State(state): State<Arc<AppState>>) -> Response {
    if let Err(e) = state.node_settings.require_loaded() {
        return json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        );
    }
    json(StatusCode::OK, setup_document(&state))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StepBody {
    status: StepStatus,
}

/// `PUT /api/setup/steps/{step}` — record a step's done/skipped state.
pub async fn setup_step_put(
    State(state): State<Arc<AppState>>,
    Path(step): Path<String>,
    body: Body,
) -> Response {
    if let Err(e) = state.node_settings.require_loaded() {
        return json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        );
    }
    let request: StepBody = match super::zfs::read_json(body).await {
        Ok(request) => request,
        Err(response) => return response,
    };
    if let Err(e) = crate::node_settings::validate_step_name(&step) {
        return json(StatusCode::BAD_REQUEST, serde_json::json!({ "error": e }));
    }
    match state.node_settings.mark_setup_step(&step, request.status) {
        Ok(setup) => json(
            StatusCode::OK,
            serde_json::to_value(setup).unwrap_or_default(),
        ),
        Err(e) => json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        ),
    }
}

/// `POST /api/setup/complete` — finish (or skip) the first-run wizard.
pub async fn setup_complete_post(State(state): State<Arc<AppState>>) -> Response {
    if let Err(e) = state.node_settings.require_loaded() {
        return json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        );
    }
    match state.node_settings.complete_setup() {
        Ok(setup) => json(
            StatusCode::OK,
            serde_json::to_value(setup).unwrap_or_default(),
        ),
        Err(e) => json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        ),
    }
}

/// `POST /api/setup/rerun` — re-open the wizard from Settings.
pub async fn setup_rerun_post(State(state): State<Arc<AppState>>) -> Response {
    if let Err(e) = state.node_settings.require_loaded() {
        return json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        );
    }
    match state.node_settings.rerun_setup() {
        Ok(setup) => json(
            StatusCode::OK,
            serde_json::to_value(setup).unwrap_or_default(),
        ),
        Err(e) => json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        ),
    }
}

/// Outcome of one attempt to settle the pending setup migration seed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupSeedOutcome {
    /// A setup record already exists (or the seed is not needed).
    NotNeeded,
    /// The agent's authoritative pool listing was stored.
    Seeded,
    /// The agent is not configured/reachable yet; the fail-safe Advanced
    /// state stays active and nothing is persisted.
    WaitingForAgent,
}

/// Persist the pending migration seed from the agent's authoritative
/// `list_pools()` answer (`has_pool = !pools.is_empty()`). A no-op once a
/// setup record exists.
pub fn seed_setup_from_pools(
    state: &AppState,
    has_pool: bool,
) -> Result<Option<crate::node_settings::SetupSettings>, String> {
    state.node_settings.seed_setup_from_agent(has_pool)
}

/// One attempt at settling the pending setup seed from the agent. Never
/// persists `completed=false` unless the agent answered with an empty pool
/// list; an unreachable or unconfigured agent leaves the seed pending and the
/// reads fail-safe (completed, Advanced).
pub async fn reconcile_setup_seed_once(state: &AppState) -> SetupSeedOutcome {
    if !state.node_settings.setup_seed_pending() {
        return SetupSeedOutcome::NotNeeded;
    }
    let Some(agent) = state.agent.as_ref() else {
        tracing::warn!(
            "first-run setup state is waiting for the agent pool listing, but the agent client is not configured; keeping the fail-safe completed Advanced state"
        );
        return SetupSeedOutcome::WaitingForAgent;
    };
    match agent.list_pools().await {
        Ok(pools) => match seed_setup_from_pools(state, !pools.is_empty()) {
            Ok(Some(_)) => {
                tracing::info!(
                    "first-run setup seeded from the agent pool listing (pools: {})",
                    pools.len()
                );
                SetupSeedOutcome::Seeded
            }
            Ok(None) => SetupSeedOutcome::NotNeeded,
            Err(e) => {
                tracing::warn!("could not persist the first-run setup seed: {e}");
                SetupSeedOutcome::WaitingForAgent
            }
        },
        Err(e) => {
            tracing::warn!("first-run setup seed is waiting for the agent pool listing: {e}");
            SetupSeedOutcome::WaitingForAgent
        }
    }
}

/// Background retry for the pending setup seed. The API can start before the
/// agent DaemonSet has imported/mounted existing pools; retry until the first
/// successful `list_pools()` answer. Until then reads stay fail-safe
/// (completed, Advanced) and nothing claiming `completed=false` is written.
pub async fn reconcile_startup(state: Arc<AppState>) {
    if !state.node_settings.setup_seed_pending() {
        return;
    }
    if state.agent.is_none() {
        let _ = reconcile_setup_seed_once(&state).await;
        return;
    }
    let mut delay = std::time::Duration::from_secs(2);
    loop {
        if !state.node_settings.setup_seed_pending() {
            return;
        }
        match reconcile_setup_seed_once(&state).await {
            SetupSeedOutcome::Seeded | SetupSeedOutcome::NotNeeded => return,
            SetupSeedOutcome::WaitingForAgent => {
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(std::time::Duration::from_secs(30));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration as ChronoDuration;

    #[test]
    fn job_manager_refuses_a_second_running_job() {
        let manager = SetupJobManager::new();
        let first = Arc::new(SetupJob::new(
            "create",
            vec!["tank".to_string()],
            vec![("preflight".to_string(), "Verify".to_string())],
        ));
        assert!(manager.add_if_idle(first.clone()).is_ok());
        let second = Arc::new(SetupJob::new(
            "import",
            vec!["old".to_string()],
            vec![("preflight".to_string(), "Verify".to_string())],
        ));
        let conflict = manager.add_if_idle(second).unwrap_err();
        assert_eq!(conflict.id, first.id());
        first.finish_success();
        assert!(manager.running().is_none());
    }

    #[test]
    fn job_steps_report_progress_and_failure() {
        let job = SetupJob::new(
            "create",
            vec!["tank".to_string()],
            vec![
                ("preflight".to_string(), "Verify".to_string()),
                ("create-pool:tank".to_string(), "Create".to_string()),
            ],
        );
        job.begin_step("preflight");
        job.complete_step("preflight", "ok", false);
        assert_eq!(job.snapshot().progress.completed, 1);
        job.begin_step("create-pool:tank");
        job.fail_step("create-pool:tank", "boom");
        job.finish_failed("boom");
        let snapshot = job.snapshot();
        assert_eq!(snapshot.state, SetupJobState::Failed);
        assert_eq!(snapshot.progress.completed, 2);
        assert_eq!(snapshot.steps[1].state, SetupStepState::Failed);
    }

    #[test]
    fn completing_a_job_with_twenty_finished_entries_keeps_twenty() {
        let manager = SetupJobManager::new();
        let mut ids = Vec::new();
        for _ in 0..20 {
            let job = Arc::new(SetupJob::new(
                "create",
                vec!["tank".to_string()],
                vec![("preflight".to_string(), "Verify".to_string())],
            ));
            ids.push(job.id());
            manager.add_if_idle(job.clone()).unwrap();
            job.finish_success();
        }
        let twenty_first = Arc::new(SetupJob::new(
            "create",
            vec!["tank".to_string()],
            vec![("preflight".to_string(), "Verify".to_string())],
        ));
        let twenty_first_id = twenty_first.id();
        manager.add_if_idle(twenty_first.clone()).unwrap();
        // While running it is kept in addition to the 20 finished jobs.
        assert_eq!(manager.list().len(), 21);
        twenty_first.finish_success();
        manager.prune();
        let list = manager.list();
        assert_eq!(list.len(), 20, "only running + newest 20 finished are kept");
        assert!(list.iter().any(|job| job.id == twenty_first_id));
        assert!(!list.iter().any(|job| job.id == ids[0]));
    }

    #[test]
    fn immediate_outcome_rejects_in_progress_and_stale_entries() {
        use crate::agent::{SelfTestEntry, SelfTestLog};
        let now = Utc::now();
        let pending = crate::smart_selftest_schedule::PendingTest {
            kind: "short".to_string(),
            started_at: now - ChronoDuration::minutes(10),
            start_hours: Some(10),
        };
        let stale = SelfTestEntry {
            kind: "short".to_string(),
            status: "completed".to_string(),
            passed: false,
            hours: Some(10),
            result: "old failure".to_string(),
        };
        let new_pass = SelfTestEntry {
            kind: "short".to_string(),
            status: "completed".to_string(),
            passed: true,
            hours: Some(10),
            result: "Completed without error".to_string(),
        };
        let mut pre_counts = HashMap::new();
        pre_counts.insert(log_entry_key(&stale), 1usize);

        let in_progress = SelfTestLog {
            available: true,
            in_progress: true,
            entries: vec![stale.clone()],
            ..Default::default()
        };
        assert!(
            immediate_outcome(&pending, &in_progress, &pre_counts, true, now).is_none(),
            "in_progress must always keep waiting even with a stale old entry"
        );

        let stale_only = SelfTestLog {
            available: true,
            in_progress: false,
            entries: vec![stale.clone()],
            ..Default::default()
        };
        assert!(
            immediate_outcome(&pending, &stale_only, &pre_counts, true, now).is_none(),
            "a pre-existing same-hour entry must not be accepted as the new result"
        );

        let finished = SelfTestLog {
            available: true,
            in_progress: false,
            entries: vec![new_pass.clone(), stale.clone()],
            ..Default::default()
        };
        let outcome = immediate_outcome(&pending, &finished, &pre_counts, true, now)
            .expect("new terminal entry");
        assert!(outcome.passed);

        // Without observing in_progress, START_GRACE applies to a new entry
        // first seen immediately after the start.
        let fresh = crate::smart_selftest_schedule::PendingTest {
            kind: "short".to_string(),
            started_at: now,
            start_hours: Some(10),
        };
        assert!(immediate_outcome(&fresh, &finished, &pre_counts, false, now).is_none());
        let after_grace = now + ChronoDuration::minutes(4);
        assert!(immediate_outcome(&fresh, &finished, &pre_counts, false, after_grace).is_some());
    }

    #[test]
    fn canonical_disk_key_strips_partition_suffix() {
        assert_eq!(canonical_disk_key("/dev/sdb1"), "/dev/sdb");
        assert_eq!(canonical_disk_key("/dev/nvme0n1p1"), "/dev/nvme0n1");
        assert_eq!(canonical_disk_key("/dev/sdb"), "/dev/sdb");
    }

    #[test]
    fn pool_contents_uses_state_records_and_excludes_other_pools() {
        let state = AppState::for_test("test-secret");
        state
            .datasets_registry
            .add(crate::datasets::ManagedDataset {
                name: "media".to_string(),
                host_path: "/var/mnt/tank/media".to_string(),
                shared: false,
                warning_acknowledged: false,
                created_at: None,
                attached_to: Vec::new(),
            })
            .unwrap();
        state
            .datasets_registry
            .add(crate::datasets::ManagedDataset {
                name: "keep".to_string(),
                host_path: "/var/mnt/other/keep".to_string(),
                shared: false,
                warning_acknowledged: false,
                created_at: None,
                attached_to: Vec::new(),
            })
            .unwrap();
        {
            let mut shares = state.shares.lock().unwrap();
            let mut req = crate::shares::CreateShareRequest {
                name: "media".to_string(),
                path: "/var/mnt/tank/media".to_string(),
                ..Default::default()
            };
            req.protocol = crate::shares::Protocol::Smb;
            shares.create(&req).unwrap();
            let mut req = crate::shares::CreateShareRequest {
                name: "othershare".to_string(),
                path: "/var/mnt/other/keep".to_string(),
                ..Default::default()
            };
            req.protocol = crate::shares::Protocol::Smb;
            shares.create(&req).unwrap();
        }
        let vm: naslos_vmd::model::VmSpec = serde_json::from_value(json!({
            "name": "win",
            "cpu": 2,
            "memMiB": 1024,
            "disk": { "sizeGB": 10 },
            "pool": "tank"
        }))
        .unwrap();
        state.vms.create(vm).unwrap();
        let other_vm: naslos_vmd::model::VmSpec = serde_json::from_value(json!({
            "name": "othervm",
            "cpu": 2,
            "memMiB": 1024,
            "disk": { "sizeGB": 10 },
            "pool": "other"
        }))
        .unwrap();
        state.vms.create(other_vm).unwrap();
        let contents = pool_contents(&state, "tank");
        assert_eq!(contents.shares, vec!["media"]);
        assert_eq!(contents.vms, vec!["win"]);
        assert!(contents.datasets.contains(&"media".to_string()));
        assert!(contents
            .datasets
            .contains(&crate::virt::vm_dataset("tank", "win")));
        assert!(!contents.datasets.contains(&"keep".to_string()));
        assert!(!contents.shares.contains(&"othershare".to_string()));
        assert!(!contents.vms.contains(&"othervm".to_string()));
    }

    #[test]
    fn contents_from_records_covers_shares_apps_vms_datasets() {
        let datasets = vec![
            crate::datasets::ManagedDataset {
                name: "media".to_string(),
                host_path: "/var/mnt/tank/media".to_string(),
                shared: false,
                warning_acknowledged: false,
                created_at: None,
                attached_to: Vec::new(),
            },
            crate::datasets::ManagedDataset {
                name: "data".to_string(),
                host_path: "/var/mnt/other/data".to_string(),
                shared: false,
                warning_acknowledged: false,
                created_at: None,
                attached_to: Vec::new(),
            },
        ];
        let shares = vec![
            crate::shares::Share {
                name: "media".to_string(),
                path: "/var/mnt/tank/media".to_string(),
                ..Default::default()
            },
            crate::shares::Share {
                name: "othershare".to_string(),
                path: "/var/mnt/other/data".to_string(),
                ..Default::default()
            },
        ];
        let apps = vec![
            crate::apps::Record {
                name: "plex".to_string(),
                datasets: vec!["media".to_string()],
                ..Default::default()
            },
            crate::apps::Record {
                name: "otherapp".to_string(),
                datasets: vec!["data".to_string()],
                ..Default::default()
            },
        ];
        let vms = vec![
            serde_json::from_value::<naslos_vmd::model::VmSpec>(json!({
                "name": "win",
                "cpu": 2,
                "memMiB": 1024,
                "disk": { "sizeGB": 10 },
                "pool": "tank"
            }))
            .unwrap(),
            serde_json::from_value::<naslos_vmd::model::VmSpec>(json!({
                "name": "othervm",
                "cpu": 2,
                "memMiB": 1024,
                "disk": { "sizeGB": 10 },
                "pool": "other"
            }))
            .unwrap(),
        ];
        let contents = contents_from_records("tank", "/var/mnt/", &datasets, &shares, &apps, &vms);
        assert_eq!(contents.datasets, vec!["media", "tank/vms/win"]);
        assert_eq!(contents.shares, vec!["media"]);
        assert_eq!(contents.apps, vec!["plex"]);
        assert_eq!(contents.vms, vec!["win"]);
        assert!(!contents.datasets.iter().any(|d| d.contains("other")));
        assert!(!contents.shares.iter().any(|s| s.contains("other")));
        assert!(!contents.apps.iter().any(|a| a.contains("other")));
        assert!(!contents.vms.iter().any(|v| v.contains("other")));
    }

    #[tokio::test]
    async fn an_unavailable_agent_leaves_the_seed_pending_and_fail_safe() {
        let dir = tempfile::tempdir().unwrap();
        let mount = dir.path().join("pools");
        std::fs::create_dir_all(&mount).unwrap();
        let path = dir.path().join("node-settings.json");
        let mut state = AppState::for_test("test-secret");
        state.node_settings = Arc::new(crate::node_settings::Store::with_roots(
            path.to_str().unwrap(),
            "/var/mnt",
            mount.to_str().unwrap(),
        ));

        // The readable empty root is not proof of a fresh node: the seed waits
        // for the agent and reads fail-safe completed/advanced.
        assert!(state.node_settings.setup_seed_pending());
        assert!(state.node_settings.setup().completed);
        assert_eq!(
            state.node_settings.setup().default_mode,
            crate::node_settings::InterfaceMode::Advanced
        );
        assert_eq!(
            reconcile_setup_seed_once(&state).await,
            SetupSeedOutcome::WaitingForAgent
        );
        assert!(state.node_settings.setup_seed_pending());
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(
            raw.get("setup").is_none(),
            "an unavailable agent must not persist completed=false"
        );

        // A later successful agent answer settles the seed. An empty list is
        // the fresh-node proof.
        let setup = seed_setup_from_pools(&state, false)
            .unwrap()
            .expect("the seed is persisted");
        assert!(!setup.completed);
        assert_eq!(
            setup.default_mode,
            crate::node_settings::InterfaceMode::Easy
        );
        assert!(!state.node_settings.setup_seed_pending());
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(raw["setup"]["completed"], false);
        assert_eq!(raw["setup"]["defaultMode"], "easy");

        // A late answer after a seed/admin write is a no-op.
        assert!(seed_setup_from_pools(&state, true).unwrap().is_none());
        assert!(!state.node_settings.setup().completed);
    }
}
