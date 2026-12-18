//! First-run setup state endpoints (FR-EASY-01/02).
//!
//! `GET /api/setup/state` is readable by every authenticated user so the shell
//! can redirect an admin and tell a non-admin that setup is in progress. The
//! writes are admin-only through the owner router and audited by the normal
//! audit middleware: record a step as done/skipped, mark setup complete (also
//! the wizard's "Skip setup"), and re-open the wizard from Settings.
//!
//! The destructive storage step itself belongs to E2/E3; this module only owns
//! the persisted state every step reads and writes.

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
use std::sync::Arc;

use crate::json;
use crate::node_settings::StepStatus;
use crate::state::AppState;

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
