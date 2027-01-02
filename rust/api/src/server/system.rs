//! System version/update/operation endpoints (spec FR-UPD).
//!
//! Admin-only (the owner router). The API reads versions, verifies the cached
//! release, and creates one upgrader Job; it never performs the upgrade itself.

use crate::json;
use crate::semver::Version;
use crate::state::AppState;
use crate::system::{
    active_phase, candidate_stepping, job_spec, new_operation_id, operation_job_name, stepping,
    system_steps_pending, Candidate, JobOptions, ReleaseFacts,
};
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
use std::sync::Arc;

fn unavailable(message: &str) -> Response {
    json(
        StatusCode::SERVICE_UNAVAILABLE,
        serde_json::json!({ "error": message }),
    )
}

fn precondition(message: &str) -> Response {
    json(
        StatusCode::PRECONDITION_FAILED,
        serde_json::json!({ "error": message }),
    )
}

/// Refuse a node-level action while a Buddy or replication transfer is
/// writing; returns the 409 response when one is in flight.
fn transfer_conflict(state: &AppState) -> Option<Response> {
    if state.replication_jobs.has_running() {
        return Some(json(
            StatusCode::CONFLICT,
            serde_json::json!({ "error": "a replication job is running" }),
        ));
    }
    if super::buddy_restore::RestoreFlight::any_in_flight() {
        return Some(json(
            StatusCode::CONFLICT,
            serde_json::json!({ "error": "a buddy restore is running" }),
        ));
    }
    None
}

/// `GET /api/system/version`
pub async fn version(State(state): State<Arc<AppState>>) -> Response {
    let release = state.system.release.clone();
    let talos = running_talos(&state).await;
    let kubernetes = running_kubernetes(&state).await;
    json(
        StatusCode::OK,
        serde_json::json!({
            "naslosVersion": release.naslos_version,
            "chartVersion": release.chart_version,
            "talosVersion": talos,
            "kubernetesVersion": kubernetes,
            "releaseTalosVersion": release.talos_version,
            "releaseKubernetesVersion": release.kubernetes_version,
            "schematicId": release.schematic_id,
            "profile": release.profile,
            "upgradable": release.upgradable() && state.updates.is_some(),
            "updatesEnabled": state.updates.is_some(),
        }),
    )
}

#[derive(Default, Deserialize)]
pub struct RebootQuery {
    #[serde(default)]
    confirm: String,
}

/// Shared pre-flight conflict check for node-level power operations (reboot /
/// shutdown): never interrupt an upgrade, app job, Buddy/cloud backup, or
/// active transfer.
async fn node_power_conflict(state: &Arc<AppState>) -> Option<Response> {
    if state.app_jobs.has_running() {
        return Some(json(
            StatusCode::CONFLICT,
            serde_json::json!({ "error": "an app install/upgrade is running" }),
        ));
    }
    if state.buddy_jobs.has_running() {
        return Some(json(
            StatusCode::CONFLICT,
            serde_json::json!({ "error": "a Buddy backup job is running" }),
        ));
    }
    if let Some(conflict) = transfer_conflict(state) {
        return Some(conflict);
    }
    if state
        .cloud
        .as_ref()
        .is_some_and(|cloud| cloud.jobs.has_running())
    {
        return Some(json(
            StatusCode::CONFLICT,
            serde_json::json!({ "error": "a cloud backup job is running" }),
        ));
    }
    if let Some(current) = read_status(state).await {
        if active_phase(&current.phase) {
            return Some(json(
                StatusCode::CONFLICT,
                serde_json::json!({
                    "error": "another system operation is running",
                    "operationId": current.id,
                }),
            ));
        }
    }
    if let Some(job) = read_job_status(state).await {
        if job.get("phase").and_then(serde_json::Value::as_str) == Some("pending") {
            return Some(json(
                StatusCode::CONFLICT,
                serde_json::json!({
                    "error": "another system operation is starting",
                    "operationId": job.get("id").and_then(serde_json::Value::as_str).unwrap_or(""),
                }),
            ));
        }
    }
    None
}

/// `POST /api/system/reboot?confirm=reboot`
///
/// A plain node reboot, deliberately independent of the release/upgrade
/// machinery so it also works on a `make install-vm` node. The response may be
/// lost when the node goes down; the UI polls `/api/system/version` after it.
pub async fn reboot_post(
    State(state): State<Arc<AppState>>,
    Query(query): Query<RebootQuery>,
) -> Response {
    if query.confirm != "reboot" {
        return json(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": "rebooting requires confirm=reboot" }),
        );
    }
    if let Some(conflict) = node_power_conflict(&state).await {
        return conflict;
    }
    let Some(talos) = state.talos.clone() else {
        return unavailable("Talos is not configured for this API");
    };
    match talos.reboot().await {
        Ok(()) => json(
            StatusCode::ACCEPTED,
            serde_json::json!({ "status": "rebooting" }),
        ),
        Err(e) => json(StatusCode::BAD_GATEWAY, serde_json::json!({ "error": e })),
    }
}

/// `POST /api/system/shutdown?confirm=shutdown`
///
/// Graceful node power-off via Talos. Guarded by the same in-flight job checks
/// as `reboot_post` so no backup, upgrade, or transfer is cut mid-flight.
pub async fn shutdown_post(
    State(state): State<Arc<AppState>>,
    Query(query): Query<RebootQuery>,
) -> Response {
    if query.confirm != "shutdown" {
        return json(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": "shutting down requires confirm=shutdown" }),
        );
    }
    if let Some(conflict) = node_power_conflict(&state).await {
        return conflict;
    }
    let Some(talos) = state.talos.clone() else {
        return unavailable("Talos is not configured for this API");
    };
    match talos.shutdown().await {
        Ok(()) => json(
            StatusCode::ACCEPTED,
            serde_json::json!({ "status": "shutting-down" }),
        ),
        Err(e) => json(StatusCode::BAD_GATEWAY, serde_json::json!({ "error": e })),
    }
}

/// The documented shape when update checks are disabled (no release feed).
fn disabled_updates(release: &crate::system::ReleaseFacts) -> serde_json::Value {
    serde_json::json!({
        "enabled": false,
        "upgradable": release.upgradable(),
        "current": release.naslos_version,
        "checkedAt": "",
        "source": "",
        "available": null,
        "stepping": {"allowed": false, "reason": "update checks are disabled"},
        "blocked": "update checks are disabled",
        "error": "",
    })
}

/// `GET /api/system/updates`
pub async fn updates_get(State(state): State<Arc<AppState>>) -> Response {
    let Some(checker) = state.updates.clone() else {
        return json(StatusCode::OK, disabled_updates(&state.system.release));
    };
    let check = checker.load_cached();
    let talos = running_talos(&state).await;
    let kubernetes = running_kubernetes(&state).await;
    render_updates(&state, check.as_ref(), &talos, &kubernetes)
}

/// `POST /api/system/updates/check`
pub async fn updates_check(State(state): State<Arc<AppState>>) -> Response {
    let Some(checker) = state.updates.clone() else {
        return json(StatusCode::OK, disabled_updates(&state.system.release));
    };
    let talos = running_talos(&state).await;
    let kubernetes = running_kubernetes(&state).await;
    let check = checker.check(&talos, &kubernetes).await;
    render_updates(&state, Some(&check), &talos, &kubernetes)
}

fn render_updates(
    state: &AppState,
    check: Option<&crate::system::UpdateCheck>,
    talos: &str,
    kubernetes: &str,
) -> Response {
    let release = &state.system.release;
    let Some(check) = check else {
        return json(
            StatusCode::OK,
            serde_json::json!({
                "enabled": true,
                "upgradable": release.upgradable(),
                "current": release.naslos_version,
                "checkedAt": "",
                "available": null,
                "stepping": {"allowed": false, "reason": "no update check has run yet"},
                "blocked": "no update check has run yet",
                "error": "",
            }),
        );
    };
    // A candidate equal to the installed release only exists to finish the
    // pending Talos/Kubernetes steps; hide it once both pins are current.
    let available = check.available.as_ref().filter(|candidate| {
        candidate.version != release.naslos_version
            || system_steps_pending(release, talos, kubernetes)
    });
    let decision =
        available.map(|candidate| candidate_stepping(release, candidate, talos, kubernetes));
    json(
        StatusCode::OK,
        serde_json::json!({
            "enabled": true,
            "upgradable": release.upgradable(),
            "current": check.current,
            "checkedAt": check.checked_at,
            "source": check.source,
            "available": available.map(Candidate::as_json),
            "stepping": {
                "allowed": decision.as_ref().map(|d| d.allowed).unwrap_or(false),
                "reason": decision.as_ref().map(|d| d.reason.clone()).unwrap_or_default(),
            },
            "blocked": check.blocked,
            "error": check.error,
        }),
    )
}

#[derive(Default, Deserialize)]
struct OperationBody {
    #[serde(default)]
    op: String,
    #[serde(default)]
    version: String,
}

/// Serialise operation creation inside the API process. The chart runs one
/// replica; the ConfigMap is the durable cross-restart lock, this closes the
/// window before the Job has written it.
static OPERATION_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `POST /api/system/operations`
pub async fn operation_post(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let body: OperationBody = match super::zfs::read_json(body).await {
        Ok(body) => body,
        Err(resp) => return resp,
    };
    let _guard = OPERATION_LOCK.lock().await;
    if !crate::system::valid_op(&body.op) {
        return json(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": "op must be naslos, talos or kubernetes" }),
        );
    }
    // An upgrade restarts node-level workloads: a streaming replication or a
    // synchronous Buddy restore must finish first (its writer is not durable
    // through the restart).
    if let Some(conflict) = transfer_conflict(&state) {
        return conflict;
    }
    let release = state.system.release.clone();
    if !release.upgradable() {
        return precondition(
            "this node was not provisioned from an installer pack; upgrade it with make install-vm",
        );
    }
    let talos_nodes = match operation_nodes(state.talos.as_ref().map(|talos| talos.nodes())) {
        Ok(nodes) => nodes,
        Err(reason) => return precondition(&reason),
    };
    let Some(checker) = state.updates.clone() else {
        return precondition("update checks are disabled");
    };
    let requested = if body.version.is_empty() {
        checker
            .load_cached()
            .and_then(|c| c.available)
            .map(|c| c.version)
            .unwrap_or_default()
    } else {
        body.version.clone()
    };
    let Some(candidate) = checker.cached_candidate(&requested) else {
        return precondition("run an update check first and choose the offered release");
    };
    if state.app_jobs.has_running() {
        return json(
            StatusCode::CONFLICT,
            serde_json::json!({ "error": "an app install/upgrade is running" }),
        );
    }
    if state.buddy_jobs.has_running() {
        return json(
            StatusCode::CONFLICT,
            serde_json::json!({ "error": "a Buddy backup job is running" }),
        );
    }
    if let Some(conflict) = transfer_conflict(&state) {
        return conflict;
    }
    if state
        .cloud
        .as_ref()
        .is_some_and(|cloud| cloud.jobs.has_running())
    {
        return json(
            StatusCode::CONFLICT,
            serde_json::json!({ "error": "a cloud backup job is running" }),
        );
    }
    if let Some(current) = read_status(&state).await {
        if active_phase(&current.phase) {
            return json(
                StatusCode::CONFLICT,
                serde_json::json!({
                    "error": "another system operation is running",
                    "operationId": current.id,
                }),
            );
        }
    }
    // The Job exists before it writes the ConfigMap; it is a lock too.
    if let Some(job) = read_job_status(&state).await {
        if job.get("phase").and_then(serde_json::Value::as_str) == Some("pending") {
            return json(
                StatusCode::CONFLICT,
                serde_json::json!({
                    "error": "another system operation is starting",
                    "operationId": job.get("id").and_then(serde_json::Value::as_str).unwrap_or(""),
                }),
            );
        }
    }

    let talos = running_talos(&state).await;
    let kubernetes = running_kubernetes(&state).await;
    if let Err(reason) = check_order(&body.op, &release, &candidate, &talos, &kubernetes) {
        return precondition(&reason);
    }
    if let Err(reason) = check_pools(&state).await {
        return precondition(&reason);
    }

    let image = if body.op == "naslos" {
        if candidate.api_image.is_empty() {
            return precondition("the release pack does not pin the API image by digest");
        }
        candidate.api_image.clone()
    } else {
        if state.system.api_image.is_empty() {
            return precondition("the API image is not configured for the upgrader Job");
        }
        state.system.api_image.clone()
    };
    if !image.contains("@sha256:") {
        return precondition(
            "the upgrader image is not digest-pinned; release a pack whose values-installer pins images",
        );
    }
    if state.system.talos_secret.is_empty() {
        return precondition("api.talosConfigSecret is not configured");
    }
    let Some(kube) = state.kube.clone() else {
        return unavailable("the Kubernetes client is not available");
    };

    let id = new_operation_id();
    let namespace = system_namespace();
    let spec = job_spec(&JobOptions {
        name: &operation_job_name(&id),
        namespace: &namespace,
        image: &image,
        op: &body.op,
        operation_id: &id,
        from: &release.naslos_version,
        version: &candidate.version,
        pack_url: &candidate.pack_url,
        pack_sha256: &candidate.pack_sha256,
        pack_sig_url: &candidate.pack_sig_url,
        pack_pubkey: checker.pack_pubkey(),
        source: checker.source(),
        release_name: &state.system.release_name,
        service_account: state.system.service_account(),
        talos_secret: &state.system.talos_secret,
        talos_nodes: &talos_nodes,
        state_pvc: &state.system.state_pvc,
        workload_namespace: &state.system.workload_namespace,
        backoff_limit: state.system.backoff_limit,
        ttl_seconds: state.system.ttl_seconds,
    });
    if let Err(e) = kube.apply(&spec).await {
        return json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": format!("creating the upgrader Job: {e}") }),
        );
    }
    json(
        StatusCode::ACCEPTED,
        serde_json::json!({ "operationId": id, "job": operation_job_name(&id) }),
    )
}

/// `GET /api/system/operations/current`
pub async fn operation_current(State(state): State<Arc<AppState>>) -> Response {
    let job = read_job_status(&state).await;
    let Some(status) = read_status(&state).await else {
        // The Job writes the ConfigMap on its first start; until then its
        // existence is the only state. Returning idle here would make the UI
        // stop polling before the operation appears.
        return match job {
            Some(mut value) => {
                let log = job_log(&state, value["id"].as_str().unwrap_or(""))
                    .await
                    .unwrap_or_default();
                value["log"] = serde_json::json!(log);
                json(StatusCode::OK, value)
            }
            None => json(
                StatusCode::OK,
                serde_json::json!({"phase": "idle", "steps": [], "log": ""}),
            ),
        };
    };
    // A new operation's Job exists before it writes the ConfigMap. Prefer the
    // newer Job so a page reload during that window does not show the previous
    // operation's terminal state and stop polling.
    if let Some(job) = &job {
        let job_id = job
            .get("id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let job_started = job
            .get("startedAt")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if job_id != status.id
            && job_started.get(..19).unwrap_or(job_started)
                >= status.started_at.get(..19).unwrap_or(&status.started_at)
        {
            let mut value = job.clone();
            let log = job_log(&state, job_id).await.unwrap_or_default();
            value["log"] = serde_json::json!(log);
            return json(StatusCode::OK, value);
        }
    }
    let log = job_log(&state, &status.id).await.unwrap_or_default();
    let mut value = serde_json::to_value(&status).unwrap_or_else(|_| serde_json::json!({}));
    value["log"] = serde_json::json!(log);
    json(StatusCode::OK, value)
}

async fn read_status(state: &AppState) -> Option<crate::upgrade::status::OperationStatus> {
    let kube = state.kube.as_ref()?;
    let namespace = system_namespace();
    let value = kube
        .get_json("configmap", state.system.configmap(), &namespace)
        .await
        .ok()??;
    let raw = value.get("data")?.get("state")?.as_str()?;
    serde_json::from_str(raw).ok()
}

async fn read_job_status(state: &AppState) -> Option<serde_json::Value> {
    let kube = state.kube.as_ref()?;
    let namespace = system_namespace();
    let jobs = kube
        .list_json(
            "jobs",
            &namespace,
            Some("app.kubernetes.io/name=naslos-system-op"),
        )
        .await
        .ok()?;
    let items = jobs.get("items")?.as_array()?;
    let job = items.iter().max_by_key(|job| {
        job.pointer("/metadata/creationTimestamp")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
    })?;
    let labels = job.get("metadata")?.get("labels")?;
    let id = labels.get("naslos.io/operation-id")?.as_str()?;
    let status = job.get("status").cloned().unwrap_or_default();
    let phase = job_phase(&status);
    Some(serde_json::json!({
        "id": id,
        "op": labels.get("naslos.io/op").and_then(serde_json::Value::as_str).unwrap_or(""),
        "from": labels.get("naslos.io/from").and_then(serde_json::Value::as_str).unwrap_or(""),
        "to": labels.get("naslos.io/to").and_then(serde_json::Value::as_str).unwrap_or(""),
        "phase": phase,
        "steps": [],
        "message": "waiting for the upgrader Job to report",
        "startedAt": job.pointer("/metadata/creationTimestamp").and_then(serde_json::Value::as_str).unwrap_or(""),
        "finishedAt": "",
        "result": "",
        "attempts": 0,
        "log": "",
    }))
}

/// The phase Kubernetes reports for an upgrader Job.
///
/// `status.succeeded/failed` alone is not enough: the Job controller can leave
/// a finished Job at `SuccessCriteriaMet` with its pod only in
/// `uncountedTerminatedPods` (observed after the 0.7.6 upgrade), and a Job in
/// that state must not keep the operation lock forever.
fn job_phase(status: &serde_json::Value) -> &'static str {
    let count = |key: &str| {
        status
            .get(key)
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
    };
    let condition = |kind: &str| {
        status
            .get("conditions")
            .and_then(serde_json::Value::as_array)
            .map(|conditions| {
                conditions.iter().any(|c| {
                    c.get("type").and_then(serde_json::Value::as_str) == Some(kind)
                        && c.get("status").and_then(serde_json::Value::as_str) == Some("True")
                })
            })
            .unwrap_or(false)
    };
    let uncounted_succeeded = status
        .pointer("/uncountedTerminatedPods/succeeded")
        .and_then(serde_json::Value::as_array)
        .map(|pods| !pods.is_empty())
        .unwrap_or(false);

    if count("succeeded") > 0
        || condition("Complete")
        || (condition("SuccessCriteriaMet") && count("active") == 0)
        || uncounted_succeeded
    {
        "succeeded"
    } else if count("failed") > 0 || condition("Failed") || condition("FailureTarget") {
        "failed"
    } else {
        "pending"
    }
}

async fn job_log(state: &AppState, id: &str) -> Option<String> {
    let kube = state.kube.as_ref()?;
    let namespace = system_namespace();
    let selector = format!("job-name={}", operation_job_name(id));
    let pods = kube
        .list_json("pods", &namespace, Some(&selector))
        .await
        .ok()?;
    let pod = pods
        .get("items")?
        .as_array()?
        .first()?
        .pointer("/metadata/name")?
        .as_str()?;
    kube.pod_logs(&namespace, pod, 100).await.ok()
}

async fn running_talos(state: &AppState) -> String {
    match &state.talos {
        Some(talos) => talos.get_version().await.unwrap_or_default(),
        None => String::new(),
    }
}

async fn running_kubernetes(state: &AppState) -> String {
    match &state.kube {
        Some(kube) => kube.server_version().await.unwrap_or_default(),
        None => String::new(),
    }
}

fn check_order(
    op: &str,
    release: &ReleaseFacts,
    candidate: &Candidate,
    talos: &str,
    kubernetes: &str,
) -> Result<(), String> {
    let target = Version::parse(&candidate.version)
        .ok_or_else(|| "the release version is not strict semver".to_string())?;
    let current = Version::parse(&release.naslos_version);
    match op {
        "naslos" => {
            if current.map(|c| target <= c).unwrap_or(false) {
                return Err(format!(
                    "{} is not newer than {}",
                    candidate.version, release.naslos_version
                ));
            }
            if Version::parse(talos) != Version::parse(&release.talos_version) {
                return Err(format!(
                    "Talos is {talos}, this release pins {}; finish the pending Talos upgrade first",
                    release.talos_version
                ));
            }
            if Version::parse(kubernetes) != Version::parse(&release.kubernetes_version) {
                return Err(format!(
                    "Kubernetes is {kubernetes}, this release pins {}; finish the pending Kubernetes upgrade first",
                    release.kubernetes_version
                ));
            }
            let decision = stepping(release, candidate, talos, kubernetes);
            if !decision.allowed {
                return Err(decision.reason);
            }
        }
        "talos" => {
            if current != Some(target) {
                return Err("upgrade Naslos to this release before upgrading Talos".into());
            }
            let (Some(running), Some(target_talos)) = (
                Version::parse(talos),
                Version::parse(&candidate.talos_version),
            ) else {
                return Err("cannot read the running Talos version".into());
            };
            if target_talos <= running {
                return Err(format!(
                    "Talos {running} is already at or ahead of {target_talos}"
                ));
            }
            if target_talos.minor_distance(&running) > 1 {
                return Err(format!(
                    "Talos {target_talos} is more than one minor ahead of {running}"
                ));
            }
        }
        "kubernetes" => {
            if current != Some(target) {
                return Err("upgrade Naslos to this release before upgrading Kubernetes".into());
            }
            if Version::parse(talos) != Version::parse(&candidate.talos_version) {
                return Err(format!(
                    "Talos is {talos}, the release pins {}; upgrade Talos first",
                    candidate.talos_version
                ));
            }
            let (Some(running), Some(target_k8s)) = (
                Version::parse(kubernetes),
                Version::parse(&candidate.kubernetes_version),
            ) else {
                return Err("cannot read the running Kubernetes version".into());
            };
            if target_k8s <= running {
                return Err(format!(
                    "Kubernetes {running} is already at or ahead of {target_k8s}"
                ));
            }
            if target_k8s.minor_distance(&running) > 1 {
                return Err(format!(
                    "Kubernetes {target_k8s} is more than one minor ahead of {running}"
                ));
            }
        }
        _ => return Err("unknown operation".into()),
    }
    Ok(())
}

async fn check_pools(state: &AppState) -> Result<(), String> {
    let Some(agent) = state.agent.as_ref() else {
        return Err("the agent is unavailable; cannot verify ZFS pool health".into());
    };
    let pools = agent
        .list_pools()
        .await
        .map_err(|e| format!("cannot verify ZFS pool health: {e}"))?;
    for pool in pools {
        if !pool.health.eq_ignore_ascii_case("ONLINE") {
            return Err(format!(
                "pool {} is {}; fix it before upgrading",
                pool.name, pool.health
            ));
        }
    }
    Ok(())
}

/// The node list the upgrader Job needs for `talosctl etcd snapshot` and
/// `talosctl upgrade`. Fail closed: a Job without nodes cannot snapshot.
fn operation_nodes(nodes: Option<&[String]>) -> Result<String, String> {
    let Some(nodes) = nodes else {
        return Err("the Talos client is not configured; cannot run a system operation".into());
    };
    if nodes.is_empty() {
        return Err(
            "the Talos node list is empty; set TALOS_NODES or use a talosconfig with node endpoints"
                .into(),
        );
    }
    Ok(nodes.join(","))
}

fn system_namespace() -> String {
    std::env::var("NASLOS_NAMESPACE").unwrap_or_else(|_| "naslos".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reboot_refuses_while_a_cloud_job_is_running() {
        let state = Arc::new(AppState::for_test("test-secret"));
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
        let response = reboot_post(
            State(state),
            Query(RebootQuery {
                confirm: "reboot".into(),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
    }

    async fn reboot(state: Arc<AppState>) -> Response {
        reboot_post(
            State(state),
            Query(RebootQuery {
                confirm: "reboot".into(),
            }),
        )
        .await
    }

    async fn upgrade(state: Arc<AppState>) -> Response {
        operation_post(State(state), Body::from(r#"{"op":"naslos"}"#)).await
    }

    fn running_replication(state: &AppState) {
        state
            .replication_jobs
            .remember_running_for_test("tank/src", "tank/dst");
    }

    #[tokio::test]
    async fn reboot_refuses_while_a_replication_job_is_running() {
        let _guard = super::super::buddy_restore::test_lock().await;
        let state = Arc::new(AppState::for_test("test-secret"));
        running_replication(&state);
        assert_eq!(reboot(state).await.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn reboot_allows_after_the_replication_job_finished() {
        let _guard = super::super::buddy_restore::test_lock().await;
        let state = Arc::new(AppState::for_test("test-secret"));
        state
            .replication_jobs
            .remember_for_test("tank/src", "tank/dst");
        assert_ne!(reboot(state).await.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn reboot_refuses_while_a_buddy_restore_is_running() {
        let _guard = super::super::buddy_restore::test_lock().await;
        let state = Arc::new(AppState::for_test("test-secret"));
        let _flight = super::super::buddy_restore::RestoreFlight::acquire("tank/src")
            .expect("restore acquires");
        assert_eq!(reboot(state).await.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn reboot_allows_after_the_buddy_restore_finished() {
        let _guard = super::super::buddy_restore::test_lock().await;
        let state = Arc::new(AppState::for_test("test-secret"));
        drop(
            super::super::buddy_restore::RestoreFlight::acquire("tank/src")
                .expect("restore acquires"),
        );
        assert_ne!(reboot(state).await.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn upgrade_refuses_while_a_replication_job_is_running() {
        let _guard = super::super::buddy_restore::test_lock().await;
        let state = Arc::new(AppState::for_test("test-secret"));
        running_replication(&state);
        assert_eq!(upgrade(state).await.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn upgrade_allows_after_the_replication_job_finished() {
        let _guard = super::super::buddy_restore::test_lock().await;
        let state = Arc::new(AppState::for_test("test-secret"));
        state
            .replication_jobs
            .remember_for_test("tank/src", "tank/dst");
        assert_ne!(upgrade(state).await.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn upgrade_refuses_while_a_buddy_restore_is_running() {
        let _guard = super::super::buddy_restore::test_lock().await;
        let state = Arc::new(AppState::for_test("test-secret"));
        let _flight = super::super::buddy_restore::RestoreFlight::acquire("tank/src")
            .expect("restore acquires");
        assert_eq!(upgrade(state).await.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn upgrade_allows_after_the_buddy_restore_finished() {
        let _guard = super::super::buddy_restore::test_lock().await;
        let state = Arc::new(AppState::for_test("test-secret"));
        drop(
            super::super::buddy_restore::RestoreFlight::acquire("tank/src")
                .expect("restore acquires"),
        );
        assert_ne!(upgrade(state).await.status(), StatusCode::CONFLICT);
    }

    fn facts() -> ReleaseFacts {
        ReleaseFacts {
            profile: "installer".into(),
            naslos_version: "0.3.0".into(),
            chart_version: "0.3.0".into(),
            talos_version: "v1.14.1".into(),
            schematic_id: "abc".into(),
            kubernetes_version: "v1.37.0".into(),
        }
    }

    fn candidate() -> Candidate {
        Candidate {
            version: "0.3.1".into(),
            talos_version: "v1.14.2".into(),
            kubernetes_version: "v1.37.1".into(),
            api_image: "ghcr.io/aessemops/naslos-api@sha256:dead".into(),
            ..Default::default()
        }
    }

    #[test]
    fn missing_talos_nodes_is_a_precondition() {
        assert!(operation_nodes(None).is_err());
        assert!(operation_nodes(Some(&[])).is_err());
    }

    #[test]
    fn talos_nodes_are_comma_separated() {
        let nodes = vec!["192.168.1.117".to_string(), "192.168.1.118".to_string()];
        assert_eq!(
            operation_nodes(Some(&nodes)).unwrap(),
            "192.168.1.117,192.168.1.118"
        );
    }

    #[test]
    fn disabled_updates_keep_the_documented_shape() {
        let value = disabled_updates(&crate::system::ReleaseFacts::default());
        assert_eq!(value["enabled"], false);
        assert!(value.get("stepping").is_some());
        assert!(value.get("available").is_some());
        assert!(value.get("blocked").is_some());
    }

    #[test]
    fn check_order_rejects_a_non_semver_candidate() {
        let mut c = candidate();
        c.version = "latest".into();
        let err = check_order("naslos", &facts(), &c, "v1.14.1", "v1.37.0").unwrap_err();
        assert!(err.contains("not strict semver"), "{err}");
    }

    #[test]
    fn check_order_naslos_requires_newer_and_matching_pins() {
        let f = facts();
        let mut c = candidate();
        c.version = f.naslos_version.clone();
        let err = check_order("naslos", &f, &c, "v1.14.1", "v1.37.0").unwrap_err();
        assert!(err.contains("not newer"), "{err}");

        c.version = candidate().version;
        c.talos_version = "v1.15.0".into();
        let mut f_talos = facts();
        f_talos.talos_version = c.talos_version.clone();
        let err = check_order("naslos", &f_talos, &c, "v1.14.1", "v1.37.0").unwrap_err();
        assert!(err.contains("Talos is v1.14.1"), "{err}");
        assert!(err.contains("this release pins v1.15.0"), "{err}");

        c.kubernetes_version = "v1.38.0".into();
        let mut f_kubernetes = facts();
        f_kubernetes.kubernetes_version = c.kubernetes_version.clone();
        let err = check_order("naslos", &f_kubernetes, &c, "v1.14.1", "v1.37.0").unwrap_err();
        assert!(err.contains("Kubernetes is v1.37.0"), "{err}");
    }

    #[test]
    fn check_order_naslos_accepts_a_current_pin_and_one_minor_step() {
        let f = facts();
        let mut c = candidate();
        assert!(check_order("naslos", &f, &c, "v1.14.1", "v1.37.0").is_ok());
        c.talos_version = "v1.15.0".into();
        c.kubernetes_version = "v1.38.0".into();
        assert!(check_order("naslos", &f, &c, "v1.14.1", "v1.37.0").is_ok());
    }

    #[test]
    fn check_order_talos_requires_naslos_first_and_a_real_step() {
        let f = facts();
        let mut c = candidate();
        c.version = "0.4.0".into();
        let err = check_order("talos", &f, &c, "v1.14.1", "v1.37.0").unwrap_err();
        assert!(
            err.contains("upgrade Naslos to this release before upgrading Talos"),
            "{err}"
        );

        c.version = f.naslos_version.clone();
        c.talos_version = "v1.15.0".into();
        assert!(check_order("talos", &f, &c, "v1.14.1", "v1.37.0").is_ok());

        let err = check_order("talos", &f, &c, "v1.15.0", "v1.37.0").unwrap_err();
        assert!(err.contains("already at or ahead"), "{err}");

        c.talos_version = "v1.16.0".into();
        let err = check_order("talos", &f, &c, "v1.14.1", "v1.37.0").unwrap_err();
        assert!(err.contains("more than one minor ahead"), "{err}");

        let err = check_order("talos", &f, &c, "nope", "v1.37.0").unwrap_err();
        assert!(
            err.contains("cannot read the running Talos version"),
            "{err}"
        );
    }

    #[test]
    fn netbird_schematic_bump_requires_the_v1_14_8_talos_target() {
        const OLD: &str = "4dd8e3a8b6203d3c14f049da8db4d3bb0d6d3e70c5e89dfcc1e709e81914f63c";
        const NEW: &str = "e9b08940bd0f10cfa3737d241ae24887f63a018a0ec11a13319c0a806b510c21";
        let mut f = facts();
        f.naslos_version = "0.7.89".into();
        f.talos_version = "v1.14.7".into();
        let mut c = candidate();
        c.version = "0.7.90".into();
        c.talos_version = "v1.14.8".into();
        assert!(stepping(&f, &c, "v1.14.7", "v1.37.0").allowed);

        let mut f_next = f.clone();
        f_next.naslos_version = c.version.clone();
        f_next.talos_version = c.talos_version.clone();
        let mut c_after = c.clone();
        c_after.version = f_next.naslos_version.clone();
        assert!(candidate_stepping(&f_next, &c_after, "v1.14.7", "v1.37.0").allowed);
        assert!(check_order("talos", &f_next, &c_after, "v1.14.7", "v1.37.0").is_ok());

        // N0 finding 3: a schematic-only change at the same Talos version is
        // refused, which is why the new schematic is paired with v1.14.8.
        let mut c_same = c_after.clone();
        c_same.talos_version = "v1.14.7".into();
        let err = check_order("talos", &f_next, &c_same, "v1.14.7", "v1.37.0").unwrap_err();
        assert!(err.contains("already at or ahead"), "{err}");

        let old_pack = crate::pack::PackMetadata {
            schematic_id: OLD.into(),
            talos_version: "v1.14.7".into(),
            ..Default::default()
        };
        let new_pack = crate::pack::PackMetadata {
            schematic_id: NEW.into(),
            talos_version: "v1.14.8".into(),
            ..Default::default()
        };
        assert_eq!(
            old_pack.talos_installer_image(),
            "factory.talos.dev/metal-installer/4dd8e3a8b6203d3c14f049da8db4d3bb0d6d3e70c5e89dfcc1e709e81914f63c:v1.14.7"
        );
        assert_eq!(
            new_pack.talos_installer_image(),
            "factory.talos.dev/metal-installer/e9b08940bd0f10cfa3737d241ae24887f63a018a0ec11a13319c0a806b510c21:v1.14.8"
        );
    }

    #[test]
    fn talos_1_15_step_is_allowed_while_kubernetes_stays() {
        let mut old = facts();
        old.naslos_version = "0.9.0".into();
        old.talos_version = "v1.14.8".into();
        let mut c = candidate();
        c.version = "0.9.1".into();
        c.talos_version = "v1.15.0".into();
        c.kubernetes_version = "v1.37.0".into();
        assert!(stepping(&old, &c, "v1.14.8", "v1.37.0").allowed);

        let mut f = old.clone();
        f.naslos_version = "0.9.1".into();
        f.talos_version = "v1.15.0".into();
        assert!(candidate_stepping(&f, &c, "v1.14.8", "v1.37.0").allowed);
        assert!(check_order("talos", &f, &c, "v1.14.8", "v1.37.0").is_ok());
        assert!(check_order("kubernetes", &f, &c, "v1.15.0", "v1.37.0").is_err());
    }

    #[test]
    fn check_order_kubernetes_requires_naslos_talos_and_a_real_step() {
        let f = facts();
        let mut c = candidate();
        c.version = "0.4.0".into();
        let err = check_order("kubernetes", &f, &c, "v1.14.1", "v1.37.0").unwrap_err();
        assert!(
            err.contains("upgrade Naslos to this release before upgrading Kubernetes"),
            "{err}"
        );

        c.version = f.naslos_version.clone();
        c.talos_version = f.talos_version.clone();
        c.kubernetes_version = "v1.38.0".into();
        assert!(check_order("kubernetes", &f, &c, "v1.14.1", "v1.37.0").is_ok());

        let err = check_order("kubernetes", &f, &c, "v1.16.0", "v1.37.0").unwrap_err();
        assert!(err.contains("upgrade Talos first"), "{err}");

        c.kubernetes_version = "v1.37.0".into();
        let err = check_order("kubernetes", &f, &c, "v1.14.1", "v1.37.0").unwrap_err();
        assert!(err.contains("already at or ahead"), "{err}");

        c.kubernetes_version = "v1.39.0".into();
        let err = check_order("kubernetes", &f, &c, "v1.14.1", "v1.37.0").unwrap_err();
        assert!(err.contains("more than one minor ahead"), "{err}");

        let err = check_order("kubernetes", &f, &c, "v1.14.1", "nope").unwrap_err();
        assert!(
            err.contains("cannot read the running Kubernetes version"),
            "{err}"
        );
    }

    #[test]
    fn check_order_rejects_an_unknown_operation() {
        let err = check_order("bogus", &facts(), &candidate(), "v1.14.1", "v1.37.0").unwrap_err();
        assert!(err.contains("unknown operation"), "{err}");
    }

    #[test]
    fn an_uncounted_succeeded_pod_alone_is_terminal() {
        // Without a condition: the pod completed but the Job controller never
        // counted it. This is the branch the lock must release on its own.
        let status = serde_json::json!({
            "uncountedTerminatedPods": {"succeeded": ["906cfad1-6e2e-4e64-a7f2-2f7009846327"]}
        });
        assert_eq!(job_phase(&status), "succeeded");
    }

    #[test]
    fn a_finished_job_with_an_uncounted_pod_is_terminal() {
        // The 0.7.6 upgrader Job: the pod completed, but the Job never counted
        // it and has no Complete condition. It must not hold the lock.
        let status = serde_json::json!({
            "conditions": [{
                "lastProbeTime": "2026-11-23T23:40:12Z",
                "lastTransitionTime": "2026-11-23T23:40:12Z",
                "message": "Reached expected number of succeeded pods",
                "reason": "CompletionsReached",
                "status": "True",
                "type": "SuccessCriteriaMet"
            }],
            "ready": 0,
            "startTime": "2026-11-23T23:39:02Z",
            "terminating": 0,
            "uncountedTerminatedPods": {"succeeded": ["906cfad1-6e2e-4e64-a7f2-2f7009846327"]}
        });
        assert_eq!(job_phase(&status), "succeeded");
    }

    #[test]
    fn job_phase_reads_counts_and_conditions() {
        assert_eq!(job_phase(&serde_json::json!({"succeeded": 1})), "succeeded");
        assert_eq!(job_phase(&serde_json::json!({"failed": 1})), "failed");
        assert_eq!(job_phase(&serde_json::json!({"active": 1})), "pending");
        assert_eq!(
            job_phase(&serde_json::json!({"conditions": [
                {"type": "Complete", "status": "True"}
            ]})),
            "succeeded"
        );
        assert_eq!(
            job_phase(&serde_json::json!({"conditions": [
                {"type": "Failed", "status": "True"}
            ]})),
            "failed"
        );
        // Success criteria met while a pod is still active is not terminal.
        assert_eq!(
            job_phase(&serde_json::json!({
                "active": 1,
                "conditions": [{"type": "SuccessCriteriaMet", "status": "True"}]
            })),
            "pending"
        );
    }
}
