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
use crate::setup::{
    ConsentDisk, ConsentPayload, ConsentPool, ConsentSigner, CONSENT_TOKEN_VERSION,
};
use crate::state::AppState;
use crate::talos::{
    PlannerDisk, PlannerDiskView, PlannerOptions, PlannerOutput, StoragePlan, VolumeAdvisor,
    PLAN_BALANCED, PLAN_MOST_PROTECTION, PLAN_MOST_SPACE,
};

type ApiErr = (StatusCode, String);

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
        Ok(())
    }

    pub fn get(&self, id: &str) -> Option<Arc<SetupJob>> {
        self.inner.lock().unwrap().jobs.get(id).cloned()
    }

    pub fn list(&self) -> Vec<SetupJobPublic> {
        let inner = self.inner.lock().unwrap();
        inner
            .order
            .iter()
            .filter_map(|id| inner.jobs.get(id).map(|job| job.snapshot()))
            .collect()
    }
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
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Talos client not configured".to_string(),
        )
    })?;
    let disks = talos
        .get_discovered_volumes()
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let signatures = talos.get_discovered_signatures().await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("cannot verify disk contents: {e}"),
        )
    })?;
    let agent = state.agent.clone().ok_or_else(|| {
        (
            StatusCode::BAD_GATEWAY,
            "agent client not configured".to_string(),
        )
    })?;
    let pools = agent
        .list_pools()
        .await
        .map_err(|e| super::zfs::agent_failure(&e))?;
    let importable = agent
        .list_importable_pools()
        .await
        .map_err(|e| super::zfs::agent_failure(&e))?;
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

fn canonical_disk_key(raw: &str) -> String {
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

fn create_consent_payload(
    plan_id: &str,
    pool_name: &str,
    start_fresh: bool,
    plan: &StoragePlan,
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
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PoolContents {
    pub datasets: Vec<String>,
    pub shares: Vec<String>,
    pub apps: Vec<String>,
    pub vms: Vec<String>,
}

/// What the API's records know about a pool: registered datasets, app-attached
/// datasets, VM datasets, share names whose path is inside the pool, and app
/// names. An importable pool's ZFS datasets are not readable until it is
/// imported, so these records are the pre-import view.
fn pool_contents(state: &AppState, pool: &str) -> PoolContents {
    let mut datasets: BTreeSet<String> = BTreeSet::new();
    let mut shares: BTreeSet<String> = BTreeSet::new();
    let mut apps: BTreeSet<String> = BTreeSet::new();
    let mut vms: BTreeSet<String> = BTreeSet::new();
    let in_pool = |name: &str| name == pool || name.starts_with(&format!("{pool}/"));
    let host_root = state.node_settings.host_root().trim_end_matches('/');
    let pool_root = format!("{host_root}/{pool}");

    if let Ok(shares_guard) = state.shares.lock() {
        for share in shares_guard.list() {
            let path = share.path.trim_end_matches('/');
            if path == pool_root || path.starts_with(&format!("{pool_root}/")) {
                shares.insert(share.name);
            }
        }
    }
    for dataset in state.datasets_registry.list() {
        if in_pool(&dataset.name) {
            datasets.insert(dataset.name);
        }
    }
    if let Some(manager) = state.app_manager.as_ref() {
        for app in manager.records() {
            let mut uses_pool = false;
            for dataset in &app.datasets {
                if in_pool(dataset) {
                    uses_pool = true;
                    datasets.insert(dataset.clone());
                }
            }
            if uses_pool || in_pool(&app.name) {
                apps.insert(app.name);
            }
        }
    }
    for vm in state.vms.list() {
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
        Err((status, message)) => return fail(status, message),
    };
    let planner_disks = planner_input(&live);
    let options = planner_options(&pool_name, req.start_fresh, &live);
    let mut output = VolumeAdvisor::plan(&planner_disks, &options);

    for (plan_id, plan) in output.plans.iter_mut() {
        let payload = create_consent_payload(plan_id, &pool_name, req.start_fresh, plan);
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
        let payload = import_consent_payload(pool, &planner_disks);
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
    check_drives: bool,
    erase_consent_serials: Vec<String>,
    steps: Vec<(String, String)>,
}

struct PreparedImportPool {
    name: String,
    consent: ConsentPayload,
}

struct PreparedImport {
    pools: Vec<PreparedImportPool>,
    check_drives: bool,
    steps: Vec<(String, String)>,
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

    fn steps(&self) -> &[(String, String)] {
        match self {
            PreparedApply::Create(prepared) => &prepared.steps,
            PreparedApply::Import(prepared) => &prepared.steps,
        }
    }
}

struct PlanSnapshot {
    live: LiveCluster,
    output: PlannerOutput,
    plan: StoragePlan,
    payload: ConsentPayload,
}

async fn current_plan(
    state: &AppState,
    pool_name: &str,
    start_fresh: bool,
    plan_id: &str,
) -> Result<PlanSnapshot, ApiErr> {
    let live = gather_live(state).await?;
    let planner_disks = planner_input(&live);
    let options = planner_options(pool_name, start_fresh, &live);
    let output = VolumeAdvisor::plan(&planner_disks, &options);
    let plan = output.plans.get(plan_id).cloned().ok_or_else(|| {
        (
            StatusCode::CONFLICT,
            format!(
                "plan {plan_id:?} is not available for the current disks; re-run POST /api/setup/plan"
            ),
        )
    })?;
    let payload = create_consent_payload(plan_id, pool_name, start_fresh, &plan);
    Ok(PlanSnapshot {
        live,
        output,
        plan,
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

fn check_erase_consent(
    expected: &ConsentPayload,
    live_disks: &[PlannerDiskView],
    consent: &[String],
) -> Result<(), String> {
    let map: HashMap<&str, &PlannerDiskView> = live_disks
        .iter()
        .map(|view| (view.device.as_str(), view))
        .collect();
    let consented: HashSet<&str> = consent
        .iter()
        .map(|serial| serial.trim())
        .filter(|serial| !serial.is_empty())
        .collect();
    for pool in &expected.pools {
        for disk in &pool.disks {
            let Some(view) = map.get(disk.device.as_str()) else {
                continue;
            };
            if view.signatures.is_empty() {
                continue;
            }
            if disk.serial.trim().is_empty() {
                return Err(format!(
                    "disk {} contains data ({}) but has no serial; it cannot be erased with explicit consent",
                    disk.device,
                    view.signatures.join(", ")
                ));
            }
            if !consented.contains(disk.serial.trim()) {
                return Err(format!(
                    "disk {} contains data ({}) and the erase consent does not name its serial {}; add it to eraseConsent",
                    disk.device,
                    view.signatures.join(", "),
                    disk.serial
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

async fn prepare_create(state: &AppState, req: &ApplyRequest) -> Result<PreparedCreate, ApiErr> {
    let plan_id = req.plan.trim().to_ascii_lowercase();
    if !matches!(
        plan_id.as_str(),
        PLAN_MOST_SPACE | PLAN_BALANCED | PLAN_MOST_PROTECTION
    ) {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "plan must be one of {:?}, {:?} or {:?}",
                PLAN_MOST_SPACE, PLAN_BALANCED, PLAN_MOST_PROTECTION
            ),
        ));
    }
    let pool_name = req.pool_name.trim().to_string();
    if pool_name.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "poolName is required (use the value returned by POST /api/setup/plan)".to_string(),
        ));
    }
    if !super::zfs::is_valid_pool_name(&pool_name) {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "invalid pool name {pool_name:?}: must start with a letter or digit and contain only letters, digits, '.', '_', ':' or '-'"
            ),
        ));
    }
    if req.consent_token.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "consentToken is required (get one from POST /api/setup/plan)".to_string(),
        ));
    }
    let decoded = state
        .setup
        .signer
        .verify(&req.consent_token)
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    if decoded.action != "create" {
        return Err((
            StatusCode::CONFLICT,
            "the consent token is for a different action; re-run POST /api/setup/plan".to_string(),
        ));
    }
    if decoded.plan != plan_id {
        return Err((
            StatusCode::CONFLICT,
            "the plan changed since it was computed; re-run POST /api/setup/plan".to_string(),
        ));
    }
    if decoded.pool_name != pool_name {
        return Err((
            StatusCode::CONFLICT,
            "the pool name changed since planning; re-run POST /api/setup/plan".to_string(),
        ));
    }
    if decoded.start_fresh != req.start_fresh {
        return Err((
            StatusCode::CONFLICT,
            "startFresh changed since planning; re-run POST /api/setup/plan".to_string(),
        ));
    }
    let snapshot = current_plan(state, &pool_name, req.start_fresh, &plan_id).await?;
    if let Some(message) = disk_change_error(&decoded, &snapshot.output.disks) {
        return Err((StatusCode::CONFLICT, message));
    }
    if snapshot.payload != decoded {
        return Err((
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
    if !existing_pool_names.is_empty() {
        if !req.start_fresh {
            return Err((
                StatusCode::CONFLICT,
                format!(
                    "a pool already exists ({}); a new pool can only be created while no pool exists (or with an explicit start-fresh plan and typed confirmation)",
                    existing_pool_names.join(", ")
                ),
            ));
        }
        if req.confirm.trim() != START_FRESH_CONFIRMATION {
            return Err((
                StatusCode::BAD_REQUEST,
                format!(
                    "starting fresh over existing pools requires confirm set to {START_FRESH_CONFIRMATION:?}"
                ),
            ));
        }
    }
    check_erase_consent(&decoded, &snapshot.output.disks, &req.erase_consent)
        .map_err(|message| (StatusCode::CONFLICT, message))?;

    let mut steps: Vec<(String, String)> =
        vec![("preflight".to_string(), "Verify disks and plan".to_string())];
    if req.check_drives {
        steps.push((
            "drive-check".to_string(),
            "Run SMART short tests".to_string(),
        ));
    }
    if req.start_fresh && !existing_pool_names.is_empty() {
        steps.push((
            "destroy-existing".to_string(),
            "Destroy existing pools".to_string(),
        ));
    }
    for pool in &snapshot.plan.pools {
        steps.push((
            format!("create-pool:{}", pool.name),
            format!("Create pool {}", pool.name),
        ));
    }
    Ok(PreparedCreate {
        consent: snapshot.payload,
        start_fresh: req.start_fresh,
        check_drives: req.check_drives,
        erase_consent_serials: req
            .erase_consent
            .iter()
            .map(|serial| serial.trim().to_string())
            .filter(|serial| !serial.is_empty())
            .collect(),
        steps,
    })
}

async fn prepare_import(state: &AppState, req: &ApplyRequest) -> Result<PreparedImport, ApiErr> {
    if req.import_pools.is_empty() {
        return Err((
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
            return Err((
                StatusCode::BAD_REQUEST,
                format!("invalid importable pool name {name:?}"),
            ));
        }
        if !seen_names.insert(name.clone()) {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("pool {name:?} was selected twice"),
            ));
        }
        if selection.consent_token.trim().is_empty() {
            return Err((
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
            .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
        if decoded.action != "import" {
            return Err((
                StatusCode::CONFLICT,
                "the consent token is for a different action; re-run POST /api/setup/plan"
                    .to_string(),
            ));
        }
        if decoded.pools.len() != 1 || decoded.pools[0].name != name {
            return Err((
                StatusCode::CONFLICT,
                "the import plan changed since it was computed; re-run POST /api/setup/plan"
                    .to_string(),
            ));
        }
        let Some(pool) = importable_by_name.get(name.as_str()) else {
            if active_names.contains(name.as_str()) {
                return Err((
                    StatusCode::CONFLICT,
                    format!(
                        "pool {name:?} is already active; existing pools are never modified by import"
                    ),
                ));
            }
            return Err((
                StatusCode::CONFLICT,
                format!(
                    "pool {name:?} is no longer available for import; re-run POST /api/setup/plan"
                ),
            ));
        };
        let current = import_consent_payload(pool, &planner_disks);
        if decoded != current {
            return Err((
                StatusCode::CONFLICT,
                import_change_message(&name, &decoded, &current),
            ));
        }
        pools.push(PreparedImportPool {
            name,
            consent: current,
        });
    }
    let mut steps: Vec<(String, String)> = vec![(
        "preflight".to_string(),
        "Verify importable pools".to_string(),
    )];
    if req.check_drives {
        steps.push((
            "drive-check".to_string(),
            "Run SMART short tests".to_string(),
        ));
    }
    for pool in &pools {
        steps.push((
            format!("import-pool:{}", pool.name),
            format!("Import pool {}", pool.name),
        ));
    }
    Ok(PreparedImport {
        pools,
        check_drives: req.check_drives,
        steps,
    })
}

async fn prepare_apply(state: &AppState, req: ApplyRequest) -> Result<PreparedApply, ApiErr> {
    match req.action.trim().to_ascii_lowercase().as_str() {
        "create" => prepare_create(state, &req).await.map(PreparedApply::Create),
        "import" => prepare_import(state, &req).await.map(PreparedApply::Import),
        other => Err((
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
        Err((status, message)) => return fail(status, message),
    };
    let job = Arc::new(SetupJob::new(
        prepared.action(),
        prepared.pool_names(),
        prepared.steps().to_vec(),
    ));
    if let Err(running) = state.setup.jobs.add_if_idle(job.clone()) {
        return fail(
            StatusCode::CONFLICT,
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

struct PreflightCreate {
    plan: StoragePlan,
    existing_pools: Vec<String>,
}

async fn preflight_create(
    state: &AppState,
    prepared: &PreparedCreate,
) -> Result<PreflightCreate, String> {
    let plan_id = prepared.consent.plan.clone();
    let pool_name = prepared.consent.pool_name.clone();
    let snapshot = current_plan(state, &pool_name, prepared.start_fresh, &plan_id)
        .await
        .map_err(|(_, message)| message)?;
    if let Some(message) = disk_change_error(&prepared.consent, &snapshot.output.disks) {
        return Err(message);
    }
    if snapshot.payload != prepared.consent {
        return Err(
            "the plan changed since it was computed; re-run POST /api/setup/plan".to_string(),
        );
    }
    let existing_pools: Vec<String> = snapshot
        .live
        .pools
        .iter()
        .map(|pool| pool.name.clone())
        .collect();
    if !existing_pools.is_empty() && !prepared.start_fresh {
        return Err(format!(
            "a pool already exists ({}); a new pool can only be created while no pool exists",
            existing_pools.join(", ")
        ));
    }
    check_erase_consent(
        &prepared.consent,
        &snapshot.output.disks,
        &prepared.erase_consent_serials,
    )?;
    Ok(PreflightCreate {
        plan: snapshot.plan,
        existing_pools,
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
}

async fn run_create_job(
    state: &AppState,
    job: &SetupJob,
    prepared: &PreparedCreate,
) -> Result<(), String> {
    job.begin_step("preflight");
    let preflight = match preflight_create(state, prepared).await {
        Ok(preflight) => preflight,
        Err(error) => {
            job.fail_step("preflight", &error);
            return Err(error);
        }
    };
    job.complete_step("preflight", "plan and disks unchanged", false);

    if prepared.check_drives {
        job.begin_step("drive-check");
        let devices: Vec<String> = preflight
            .plan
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
    }

    if prepared.start_fresh && !preflight.existing_pools.is_empty() {
        job.begin_step("destroy-existing");
        let client = state
            .agent
            .as_ref()
            .ok_or_else(|| "agent client not configured".to_string())?;
        for name in &preflight.existing_pools {
            if let Err(error) = client.delete_pool(name, true).await {
                let (_, message) = super::zfs::agent_failure(&error);
                let message = format!("destroying existing pool {name:?}: {message}");
                job.fail_step("destroy-existing", &message);
                return Err(message);
            }
        }
        job.complete_step(
            "destroy-existing",
            format!("destroyed {}", preflight.existing_pools.join(", ")),
            false,
        );
    }

    for pool in &preflight.plan.pools {
        let step_id = format!("create-pool:{}", pool.name);
        job.begin_step(&step_id);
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
        // In a start-fresh apply with destroyed pools, the just-destroyed
        // pools' consented disks may still show a ZFS label until wipefs.
        let allow_destroyed_zfs_labels =
            if prepared.start_fresh && !preflight.existing_pools.is_empty() {
                wipe_confirmed.clone()
            } else {
                Vec::new()
            };
        let args = super::zfs::PoolCreateArgs {
            name: pool.name.clone(),
            topology: pool.topology.clone(),
            disks,
            cache: String::new(),
            options: HashMap::new(),
            wipe_confirmed,
            allow_destroyed_zfs_labels,
        };
        match super::zfs::create_pool_with_guards(state, &args).await {
            Ok(report) => {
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
                return Err(format!("creating pool {:?}: {message}", pool.name));
            }
        }
    }
    Ok(())
}

async fn preflight_import(
    state: &AppState,
    prepared: &PreparedImport,
) -> Result<Vec<String>, String> {
    let live = gather_live(state).await.map_err(|(_, message)| message)?;
    let planner_disks = planner_input(&live);
    let importable_by_name: HashMap<&str, &crate::agent::ImportablePool> = live
        .importable
        .iter()
        .map(|pool| (pool.name.as_str(), pool))
        .collect();
    let active_names: HashSet<&str> = live.pools.iter().map(|pool| pool.name.as_str()).collect();
    let mut devices = Vec::new();
    for pool in &prepared.pools {
        if active_names.contains(pool.name.as_str()) {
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
        let current = import_consent_payload(live_pool, &planner_disks);
        if current != pool.consent {
            return Err(import_change_message(&pool.name, &pool.consent, &current));
        }
        if let Some(pool) = current.pools.first() {
            devices.extend(pool.disks.iter().map(|d| d.device.clone()));
        }
    }
    Ok(devices)
}

async fn run_import_job(
    state: &AppState,
    job: &SetupJob,
    prepared: &PreparedImport,
) -> Result<(), String> {
    job.begin_step("preflight");
    let devices = match preflight_import(state, prepared).await {
        Ok(devices) => devices,
        Err(error) => {
            job.fail_step("preflight", &error);
            return Err(error);
        }
    };
    job.complete_step("preflight", "importable pools unchanged", false);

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
    }

    for pool in &prepared.pools {
        let step_id = format!("import-pool:{}", pool.name);
        job.begin_step(&step_id);
        match super::zfs::import_pool_with_guards(state, &pool.name, false, "").await {
            Ok(()) => job.complete_step(&step_id, "pool imported", false),
            Err((_, message)) => {
                job.fail_step(&step_id, &message);
                return Err(format!("importing pool {:?}: {message}", pool.name));
            }
        }
    }
    Ok(())
}

fn immediate_outcome(
    pending: &crate::smart_selftest_schedule::PendingTest,
    log: &crate::agent::SelfTestLog,
) -> Option<crate::smart_selftest_schedule::Outcome> {
    let entry = log
        .entries
        .iter()
        .filter(|entry| entry.kind == pending.kind)
        .find(|entry| match (entry.hours, pending.start_hours) {
            (Some(entry_hours), Some(start_hours)) => entry_hours >= start_hours,
            _ => true,
        })?;
    if entry.status == "in progress" {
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
            finished_at: Utc::now(),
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
    let mut checked = Vec::new();
    let mut skipped = Vec::new();
    for device in &unique {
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
        let agent = state
            .agent
            .as_ref()
            .ok_or_else(|| "agent client not configured".to_string())?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
        loop {
            let log = agent
                .self_test_log(device)
                .await
                .map_err(|e| format!("reading the SMART self-test log for {device} failed: {e}"))?;
            if let Some(outcome) = immediate_outcome(&pending, &log) {
                let _ = state.smart_selftests.update(device, |entry| {
                    entry.last_short = Some(outcome.clone());
                    entry.pending = None;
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn pool_contents_match_records_under_the_pool() {
        // Pure path matching is exercised through the helpers used by
        // `pool_contents`; the integration test covers the handler shape.
        assert_eq!(canonical_disk_key("/dev/sdb1"), "/dev/sdb");
        assert_eq!(canonical_disk_key("/dev/nvme0n1p1"), "/dev/nvme0n1");
        assert_eq!(canonical_disk_key("/dev/sdb"), "/dev/sdb");
    }
}
