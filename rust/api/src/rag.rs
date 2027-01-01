//! Per-dataset indexing pipeline and admin state (FR-RAG-05..15, 21, C2).
//!
//! The API validates per-dataset settings, runs a background cycle that asks
//! the files broker to scan/extract/store, requests embeddings with the API's
//! own key custody, and returns vectors to the broker. API keys never reach
//! the root broker pod; the broker only receives text-free vector requests.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Notify;

use crate::ai::{self, ConnectionInput, ModelClient, ValidatedConnection};
use crate::node_settings::{
    AiConnection, CloudConsent, DatasetIndexSettings, DEFAULT_INDEX_MAX_FILE_BYTES,
};
use crate::state::AppState;

/// Default hourly rescan cadence (FR-RAG-13).
pub const DEFAULT_RESCAN_SECS: u64 = 3600;
/// Minimum pool free space before indexing pauses (env override for tests).
pub const DEFAULT_MIN_POOL_FREE_BYTES: u64 = 1024 * 1024 * 1024;
/// Bounded embedding request batch size.
pub const EMBED_BATCH: usize = 16;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeState {
    /// `idle`, `scanning`, `paused`, `cap_reached`, `disabled`, `error`.
    #[serde(default)]
    pub phase: String,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub backoff_until: Option<DateTime<Utc>>,
    #[serde(default)]
    pub consecutive_failures: u32,
    #[serde(default)]
    pub alert_sent: bool,
    #[serde(default)]
    pub building: Option<String>,
    #[serde(default)]
    pub last_scan_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub last_success_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub dirty: bool,
}

/// In-process runtime state and change notification for the indexer.
pub struct RagManager {
    inner: Mutex<HashMap<String, RuntimeState>>,
    dirty: Mutex<HashSet<String>>,
    notify: Notify,
    backoff_base_secs: Mutex<u64>,
}

impl Default for RagManager {
    fn default() -> Self {
        Self::new()
    }
}

impl RagManager {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            dirty: Mutex::new(HashSet::new()),
            notify: Notify::new(),
            backoff_base_secs: Mutex::new(300),
        }
    }

    pub fn get(&self, key: &str) -> RuntimeState {
        self.inner
            .lock()
            .unwrap()
            .get(key)
            .cloned()
            .unwrap_or_default()
    }

    pub fn set(&self, key: &str, state: RuntimeState) {
        self.inner.lock().unwrap().insert(key.to_string(), state);
    }

    pub fn update(&self, key: &str, f: impl FnOnce(&mut RuntimeState)) -> RuntimeState {
        let mut map = self.inner.lock().unwrap();
        let state = map.entry(key.to_string()).or_default();
        f(state);
        state.clone()
    }

    pub fn remove(&self, key: &str) {
        self.inner.lock().unwrap().remove(key);
    }

    /// Mark a dataset changed so the indexer rescans immediately (FR-FILE-13
    /// browser-change trigger, FR-RAG-13 immediate rescan).
    pub fn notify_change(&self, dataset: &str) {
        self.dirty.lock().unwrap().insert(dataset.to_string());
        self.notify.notify_one();
    }

    pub fn dirty_datasets(&self) -> Vec<String> {
        let mut set = self.dirty.lock().unwrap();
        let out = set.iter().cloned().collect();
        set.clear();
        out
    }

    pub async fn notified(&self) {
        self.notify.notified().await;
    }

    /// Test/tuning hook for exponential provider backoff.
    pub fn set_backoff_base_secs(&self, secs: u64) {
        *self.backoff_base_secs.lock().unwrap() = secs.max(1);
    }

    pub fn backoff_base_secs(&self) -> u64 {
        *self.backoff_base_secs.lock().unwrap()
    }

    pub fn rescan_secs() -> u64 {
        std::env::var("RAG_RESCAN_INTERVAL_SECS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|value| *value >= 1)
            .unwrap_or(DEFAULT_RESCAN_SECS)
    }

    pub fn min_pool_free_bytes() -> u64 {
        std::env::var("RAG_MIN_POOL_FREE_BYTES")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(DEFAULT_MIN_POOL_FREE_BYTES)
    }
}

// ---------------------------------------------------------------------------
// Broker response mirrors (camelCase JSON)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BrokerCounts {
    #[serde(default)]
    pub files: u64,
    #[serde(default)]
    pub indexed_files: u64,
    #[serde(default)]
    pub name_only_files: u64,
    #[serde(default)]
    pub failed_files: u64,
    #[serde(default)]
    pub chunks: u64,
    #[serde(default)]
    pub embedded_chunks: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BrokerBuilding {
    pub build_id: String,
    pub signature: String,
    pub dimension: u32,
    pub counts: BrokerCounts,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BrokerStatus {
    #[serde(default)]
    pub dataset: String,
    #[serde(default)]
    pub exists: bool,
    #[serde(default)]
    pub signature: Option<String>,
    #[serde(default)]
    pub dimension: u32,
    #[serde(default)]
    pub chunk_cap: u64,
    #[serde(default)]
    pub counts: BrokerCounts,
    #[serde(default)]
    pub tokens_this_month: u64,
    #[serde(default)]
    pub month: String,
    #[serde(default)]
    pub needs_rebuild: bool,
    #[serde(default)]
    pub corrupt_recovered: bool,
    #[serde(default)]
    pub corrupt_moved_aside: Option<String>,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub building: Option<BrokerBuilding>,
    #[serde(default)]
    pub cap_reached: bool,
    #[serde(default)]
    pub keyword_available: bool,
    #[serde(default)]
    pub semantic_available: bool,
    #[serde(default)]
    pub fallback: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrokerDryScan {
    #[serde(default)]
    pub files: u64,
    #[serde(default)]
    pub total_bytes: u64,
    #[serde(default)]
    pub extractable_files: u64,
    #[serde(default)]
    pub name_only_files: u64,
    #[serde(default)]
    pub too_large_files: u64,
    #[serde(default)]
    pub excluded_entries: u64,
    #[serde(default)]
    pub estimated_tokens: u64,
    #[serde(default)]
    pub read_only: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrokerSync {
    #[serde(default)]
    pub scanned: u64,
    #[serde(default)]
    pub extracted: u64,
    #[serde(default)]
    pub failed: u64,
    #[serde(default)]
    pub removed: u64,
    #[serde(default)]
    pub pending_chunks: u64,
    #[serde(default)]
    pub chunks: u64,
    #[serde(default)]
    pub more: bool,
    #[serde(default)]
    pub cap_reached: bool,
    #[serde(default)]
    pub needs_rebuild: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrokerPendingChunk {
    pub id: i64,
    pub path: String,
    pub text: String,
    #[serde(default)]
    pub tokens: i64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrokerPending {
    #[serde(default)]
    pub chunks: Vec<BrokerPendingChunk>,
    #[serde(default)]
    pub total_pending: u64,
    #[serde(default)]
    pub cap_reached: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrokerVectors {
    #[serde(default)]
    pub applied: usize,
    #[serde(default)]
    pub tokens_this_month: u64,
    #[serde(default)]
    pub excluded: usize,
}

// ---------------------------------------------------------------------------
// Settings/connection helpers
// ---------------------------------------------------------------------------

pub fn connection_scope(connection: &AiConnection) -> String {
    ai::connection_view(connection).scope.to_string()
}

pub fn connection_scope_with_config(
    connection: &AiConnection,
    config: &crate::ai::AiNetConfig,
) -> String {
    ai::connection_view_with_config(connection, config)
        .scope
        .to_string()
}

pub fn validated_connection(
    state: &AppState,
    connection: &AiConnection,
) -> Result<ValidatedConnection, String> {
    let input = ConnectionInput {
        name: connection.name.clone(),
        provider: connection.provider,
        base_url: connection.base_url.clone(),
        embedding_model: connection.embedding_model.clone(),
        embedding_dimension: connection.embedding_dimension,
        answer_model: connection.answer_model.clone(),
        private_network: connection.private_network,
        enabled: connection.enabled,
        api_key: None,
        clear_api_key: false,
    };
    ai::normalize_connection(&input, &state.ai_net)
}

/// Whether the recorded consent covers this connection + dataset (FR-RAG-06).
/// Consent is bound to the exact connection id as well as the provider, so
/// switching between two connections sharing a provider requires re-consent.
pub fn consent_valid(
    consent: Option<&CloudConsent>,
    connection: &AiConnection,
    dataset_key: &str,
    dataset_name: &str,
) -> bool {
    consent.is_some_and(|consent| {
        consent.connection_id == connection.id
            && consent.provider == connection.provider
            && consent.dataset == dataset_key
            && consent.dataset_name == dataset_name
            && consent.accepted_at.is_some()
    })
}

/// Whether a cloud embedding connection may receive query/file text under the
/// dataset's recorded FR-RAG-06 consent. Local connections never require cloud
/// consent.
pub fn connection_consent_ok(
    settings: &DatasetIndexSettings,
    connection: &AiConnection,
    dataset_key: &str,
    dataset_name: &str,
) -> bool {
    connection_consent_ok_with_config(
        settings,
        connection,
        dataset_key,
        dataset_name,
        &crate::ai::fallback_net_config(),
    )
}

pub fn connection_consent_ok_with_config(
    settings: &DatasetIndexSettings,
    connection: &AiConnection,
    dataset_key: &str,
    dataset_name: &str,
    config: &crate::ai::AiNetConfig,
) -> bool {
    if connection_scope_with_config(connection, config) != "cloud" {
        return true;
    }
    consent_valid(
        settings.cloud_consent.as_ref(),
        connection,
        dataset_key,
        dataset_name,
    )
}

/// Whether a cloud answer provider may receive questions/passages under the
/// dataset's FR-RAG-06 consent. A dedicated answer consent is recorded when the
/// answer provider differs from the embedding provider (or embeddings stay
/// local); an existing embedding consent naming the same provider + dataset is
/// still accepted for backward compatibility. Local answers need no consent.
pub fn answer_connection_consent_ok(
    settings: &DatasetIndexSettings,
    connection: &AiConnection,
    dataset_key: &str,
    dataset_name: &str,
) -> bool {
    answer_connection_consent_ok_with_config(
        settings,
        connection,
        dataset_key,
        dataset_name,
        &crate::ai::fallback_net_config(),
    )
}

pub fn answer_connection_consent_ok_with_config(
    settings: &DatasetIndexSettings,
    connection: &AiConnection,
    dataset_key: &str,
    dataset_name: &str,
    config: &crate::ai::AiNetConfig,
) -> bool {
    if connection_scope_with_config(connection, config) != "cloud" {
        return true;
    }
    consent_valid(
        settings.answer_cloud_consent.as_ref(),
        connection,
        dataset_key,
        dataset_name,
    ) || (connection.id == settings.embedding_connection_id
        && consent_valid(
            settings.cloud_consent.as_ref(),
            connection,
            dataset_key,
            dataset_name,
        ))
}

pub fn effective_embedding_model(
    settings: &DatasetIndexSettings,
    connection: &AiConnection,
) -> String {
    let trimmed = settings.embedding_model.trim();
    if trimmed.is_empty() {
        connection.embedding_model.trim().to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn model_signature(connection: &AiConnection, model: &str, dimension: u32) -> String {
    format!("{}:{}:{}", connection.id, model, dimension)
}

/// Whether a dataset is encrypted and needs the "text leaves the encrypted
/// boundary" warning (FR-RAG-06).
pub fn dataset_encrypted(dataset: &crate::agent::Dataset) -> bool {
    let encryption = dataset.encryption.trim().to_ascii_lowercase();
    !encryption.is_empty() && encryption != "off" && encryption != "-" && encryption != "none"
}

pub const ENCRYPTED_WARNING: &str = "This dataset is encrypted. Extracted text and embeddings leave the encrypted boundary and are stored outside the encrypted storage.";

fn broker_client(state: &AppState) -> Result<Arc<crate::files::Client>, String> {
    if let Some(client) = &state.files {
        return Ok(client.clone());
    }
    if let Some(problem) = &state.files_config_error {
        return Err(format!(
            "files service is unavailable (misconfigured): {problem}"
        ));
    }
    Err("files service is unavailable".to_string())
}

async fn broker_post_value(
    state: &AppState,
    path: &str,
    body: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let client = broker_client(state)?;
    client
        .post_json_value(path, body)
        .await
        .map_err(|e| e.message)
}

pub async fn broker_status(state: &AppState, dataset_name: &str) -> Result<BrokerStatus, String> {
    let value = broker_post_value(
        state,
        "/api/v1/index/status",
        &json!({ "dataset": dataset_name }),
    )
    .await?;
    serde_json::from_value(value).map_err(|e| format!("decoding index status: {e}"))
}

pub async fn broker_delete_index(state: &AppState, dataset_name: &str) -> Result<(), String> {
    broker_post_value(
        state,
        "/api/v1/index/delete",
        &json!({ "dataset": dataset_name }),
    )
    .await
    .map(|_| ())
}

// ---------------------------------------------------------------------------
// Load control
// ---------------------------------------------------------------------------

/// Pure load-control gate (FR-RAG-13): pause during scrub/resilver and when
/// the pool's free space is below the threshold.
pub fn load_pause_reason(
    pool: Option<&crate::agent::Pool>,
    health: Option<&crate::agent::PoolHealth>,
    min_free_bytes: u64,
) -> Option<String> {
    if let Some(health) = health {
        if let Some(scan) = &health.scan_status {
            let function = scan.function.to_ascii_lowercase();
            let state = scan.state.to_ascii_lowercase();
            if scan.in_progress
                && (function.contains("scrub")
                    || function.contains("resilver")
                    || state.contains("scrub")
                    || state.contains("resilv"))
            {
                return Some(format!(
                    "paused during pool {} ({} in progress)",
                    health.name,
                    if function.contains("resilv") {
                        "resilver"
                    } else {
                        "scrub"
                    }
                ));
            }
        }
    }
    if let Some(pool) = pool {
        if let Some(free) = crate::metrics::parse_zfs_size(&pool.free) {
            if free < min_free_bytes {
                return Some(format!(
                    "paused: pool {} has low free space ({} bytes free)",
                    pool.name, free
                ));
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Embedding call (API holds the key; broker never sees it)
// ---------------------------------------------------------------------------

async fn embed_batch(
    state: &AppState,
    connection: &AiConnection,
    model: &str,
    expected_dimension: u32,
    chunks: &[BrokerPendingChunk],
) -> Result<Vec<Vec<f32>>, String> {
    let validated = validated_connection(state, connection)?;
    let api_key = if connection.has_api_key {
        ai::load_api_key(state, &connection.id).await?
    } else {
        None
    };
    let client = ModelClient::new(validated.endpoint, &state.ai_net, api_key.as_deref());
    let inputs: Vec<String> = chunks.iter().map(|chunk| chunk.text.clone()).collect();
    let vectors = client.embed(model, &inputs).await.map_err(|error| {
        format!(
            "embedding provider error ({}): {}",
            error.code(),
            error.message()
        )
    })?;
    for vector in &vectors {
        if vector.len() as u32 != expected_dimension {
            return Err(format!(
                "embedding dimension mismatch: expected {expected_dimension}, provider returned {}",
                vector.len()
            ));
        }
    }
    Ok(vectors)
}

// ---------------------------------------------------------------------------
// Indexer cycle
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CycleOutcome {
    pub dataset: String,
    pub phase: String,
    pub reason: Option<String>,
    pub indexed_files: u64,
    pub chunks: u64,
    pub embedded: u64,
    pub scanned: u64,
}

fn runtime_for_key(state: &AppState, key: &str) -> RuntimeState {
    state.rag.get(key)
}

fn set_runtime(state: &AppState, key: &str, f: impl FnOnce(&mut RuntimeState)) -> RuntimeState {
    state.rag.update(key, f)
}

fn index_settings_payload(
    settings: &DatasetIndexSettings,
    signature: &str,
    dimension: u32,
) -> serde_json::Value {
    json!({
        "dataset": "",
        "settings": {
            "excludedFolders": settings.excluded_folders,
            "maxFileBytes": if settings.max_file_bytes == 0 { DEFAULT_INDEX_MAX_FILE_BYTES } else { settings.max_file_bytes },
            "ocrLanguages": settings.ocr_languages,
            "dimension": dimension,
            "signature": signature,
            "monthlyTokenCap": settings.monthly_token_cap,
        },
        "batch": 16,
    })
}

fn normalized_connection_endpoint(
    state: &AppState,
    connection: &AiConnection,
) -> Result<String, String> {
    ai::egress::validate_url(
        &connection.base_url,
        connection.private_network,
        &state.ai_net,
    )
    .map(|endpoint| endpoint.base_url)
}

/// Re-check the live settings before each provider call. Returns a stop
/// `(phase, reason)` when the dataset was disabled, the embedding connection
/// or its normalized endpoint changed, the model changed, or cloud consent
/// no longer covers the connection.
#[allow(clippy::too_many_arguments)]
fn embedding_cycle_stop_reason(
    state: &AppState,
    key: &str,
    dataset_name: &str,
    started_settings: &DatasetIndexSettings,
    started_connection: &AiConnection,
    started_endpoint: &str,
) -> Option<(&'static str, String)> {
    let ai = state.node_settings.ai();
    let Some(live_settings) = ai.datasets.iter().find(|entry| entry.dataset == key) else {
        return Some((
            "disabled",
            "indexing settings were removed; indexing cycle stopped".to_string(),
        ));
    };
    if !live_settings.enabled {
        return Some((
            "disabled",
            "indexing was disabled; indexing cycle stopped".to_string(),
        ));
    }
    if live_settings.embedding_connection_id != started_connection.id {
        return Some((
            "paused",
            "the embedding connection changed; indexing cycle stopped".to_string(),
        ));
    }
    let Some(live_connection) = ai
        .connections
        .iter()
        .find(|connection| connection.id == started_connection.id)
    else {
        return Some((
            "paused",
            "the embedding connection was removed; indexing cycle stopped".to_string(),
        ));
    };
    if !live_connection.enabled {
        return Some((
            "paused",
            "the embedding connection was disabled; indexing cycle stopped".to_string(),
        ));
    }
    if live_connection.provider != started_connection.provider
        || live_connection.private_network != started_connection.private_network
    {
        return Some((
            "paused",
            "the embedding connection endpoint changed; indexing cycle stopped".to_string(),
        ));
    }
    match normalized_connection_endpoint(state, live_connection) {
        Ok(endpoint) if endpoint == started_endpoint => {}
        _ => {
            return Some((
                "paused",
                "the embedding connection endpoint changed; indexing cycle stopped".to_string(),
            ))
        }
    }
    if effective_embedding_model(live_settings, live_connection)
        != effective_embedding_model(started_settings, started_connection)
        || live_connection.embedding_dimension != started_connection.embedding_dimension
    {
        return Some((
            "paused",
            "the embedding model changed; indexing cycle stopped".to_string(),
        ));
    }
    if !connection_consent_ok_with_config(
        live_settings,
        live_connection,
        key,
        dataset_name,
        &state.ai_net,
    ) {
        return Some((
            "paused",
            "cloud consent is no longer valid; indexing cycle stopped".to_string(),
        ));
    }
    None
}

async fn resolve_dataset(state: &AppState, key: &str) -> Result<crate::agent::Dataset, String> {
    let Some(agent) = state.agent.as_ref() else {
        return Err("the agent is unavailable; datasets cannot be resolved".to_string());
    };
    let datasets = agent
        .list_datasets()
        .await
        .map_err(|e| format!("the agent is unavailable; datasets cannot be resolved: {e}"))?;
    datasets
        .into_iter()
        .find(|dataset| {
            let id = if dataset.guid.trim().is_empty() {
                dataset.name.clone()
            } else {
                dataset.guid.clone()
            };
            id == key || dataset.name == key
        })
        .ok_or_else(|| format!("dataset {key} was not found"))
}

async fn load_pause(state: &AppState, dataset_name: &str) -> Option<String> {
    let agent = state.agent.as_ref()?;
    let pool_name = dataset_name.split('/').next().unwrap_or(dataset_name);
    let pools = match agent.list_pools().await {
        Ok(pools) => pools,
        Err(e) => return Some(format!("paused: agent pool listing unavailable ({e})")),
    };
    let pool = pools.into_iter().find(|pool| pool.name == pool_name);
    if pool.is_none() {
        return Some(format!("paused: pool {pool_name} is not available"));
    }
    let health = agent.pool_health(pool_name).await.ok();
    load_pause_reason(
        pool.as_ref(),
        health.as_ref(),
        RagManager::min_pool_free_bytes(),
    )
}

/// Run one indexing cycle for a single dataset key. Updates runtime state and
/// returns the outcome; provider failures pause with backoff and alert once.
pub async fn run_dataset(state: &Arc<AppState>, key: &str) -> CycleOutcome {
    let settings = match state
        .node_settings
        .ai()
        .datasets
        .iter()
        .find(|entry| entry.dataset == key)
        .cloned()
    {
        Some(settings) => settings,
        None => {
            return CycleOutcome {
                dataset: key.to_string(),
                phase: "disabled".to_string(),
                ..Default::default()
            }
        }
    };
    if !settings.enabled {
        let runtime = set_runtime(state, key, |runtime| {
            runtime.phase = "disabled".to_string();
            runtime.reason = None;
            runtime.dirty = false;
        });
        return CycleOutcome {
            dataset: key.to_string(),
            phase: runtime.phase,
            reason: runtime.reason,
            ..Default::default()
        };
    }

    let dataset = match resolve_dataset(state, key).await {
        Ok(dataset) => dataset,
        Err(message) => {
            let runtime = set_runtime(state, key, |runtime| {
                runtime.phase = "paused".to_string();
                runtime.reason = Some(message.clone());
                runtime.last_error = Some(message.clone());
                runtime.dirty = false;
            });
            return CycleOutcome {
                dataset: key.to_string(),
                phase: runtime.phase,
                reason: runtime.reason,
                ..Default::default()
            };
        }
    };
    let dataset_name = dataset.name.clone();

    let ai_settings = state.node_settings.ai();
    let connection = ai_settings
        .connections
        .iter()
        .find(|connection| connection.id == settings.embedding_connection_id)
        .cloned();
    let Some(connection) = connection.filter(|connection| connection.enabled) else {
        let runtime = set_runtime(state, key, |runtime| {
            runtime.phase = "paused".to_string();
            runtime.reason = Some("embedding connection is missing or disabled".to_string());
            runtime.dirty = false;
        });
        return CycleOutcome {
            dataset: key.to_string(),
            phase: runtime.phase,
            reason: runtime.reason,
            ..Default::default()
        };
    };
    let model = effective_embedding_model(&settings, &connection);
    let dimension = connection.embedding_dimension.unwrap_or(0);
    if model.trim().is_empty() || dimension == 0 {
        let runtime = set_runtime(state, key, |runtime| {
            runtime.phase = "paused".to_string();
            runtime.reason =
                Some("embedding connection has no model or dimension configured".to_string());
            runtime.dirty = false;
        });
        return CycleOutcome {
            dataset: key.to_string(),
            phase: runtime.phase,
            reason: runtime.reason,
            ..Default::default()
        };
    }
    let scope = connection_scope_with_config(&connection, &state.ai_net);
    if scope == "cloud"
        && !connection_consent_ok_with_config(
            &settings,
            &connection,
            key,
            &dataset_name,
            &state.ai_net,
        )
    {
        let runtime = set_runtime(state, key, |runtime| {
            runtime.phase = "paused".to_string();
            runtime.reason = Some("cloud consent is required before indexing this dataset".into());
            runtime.dirty = false;
        });
        return CycleOutcome {
            dataset: key.to_string(),
            phase: runtime.phase,
            reason: runtime.reason,
            ..Default::default()
        };
    }
    let started_endpoint = match normalized_connection_endpoint(state, &connection) {
        Ok(endpoint) => endpoint,
        Err(message) => {
            let runtime = set_runtime(state, key, |runtime| {
                runtime.phase = "paused".to_string();
                runtime.reason = Some(message.clone());
                runtime.last_error = Some(message);
                runtime.dirty = false;
            });
            return CycleOutcome {
                dataset: key.to_string(),
                phase: runtime.phase,
                reason: runtime.reason,
                ..Default::default()
            };
        }
    };

    // Backoff gate.
    let runtime = runtime_for_key(state, key);
    if let Some(until) = runtime.backoff_until {
        if Utc::now() < until {
            let reason = format!("provider backoff until {}", until.to_rfc3339());
            let runtime = set_runtime(state, key, |runtime| {
                runtime.phase = "paused".to_string();
                runtime.reason = Some(reason.clone());
                runtime.dirty = false;
            });
            return CycleOutcome {
                dataset: key.to_string(),
                phase: runtime.phase,
                reason: runtime.reason,
                ..Default::default()
            };
        }
    }

    // Pool scrub/resilver and free-space load control.
    if let Some(reason) = load_pause(state, &dataset_name).await {
        let runtime = set_runtime(state, key, |runtime| {
            runtime.phase = "paused".to_string();
            runtime.reason = Some(reason.clone());
            runtime.dirty = false;
        });
        return CycleOutcome {
            dataset: key.to_string(),
            phase: runtime.phase,
            reason: runtime.reason,
            ..Default::default()
        };
    }

    // Initial broker status.
    let status = match broker_status(state, &dataset_name).await {
        Ok(status) => status,
        Err(message) => {
            let runtime = set_runtime(state, key, |runtime| {
                runtime.phase = "paused".to_string();
                runtime.reason = Some(message.clone());
                runtime.last_error = Some(message);
                runtime.dirty = false;
            });
            return CycleOutcome {
                dataset: key.to_string(),
                phase: runtime.phase,
                reason: runtime.reason,
                ..Default::default()
            };
        }
    };
    if status.read_only {
        let reasoning = "dataset is read-only; indexing is refused".to_string();
        let runtime = set_runtime(state, key, |runtime| {
            runtime.phase = "paused".to_string();
            runtime.reason = Some(reasoning.clone());
            runtime.dirty = false;
        });
        return CycleOutcome {
            dataset: key.to_string(),
            phase: runtime.phase,
            reason: runtime.reason,
            ..Default::default()
        };
    }

    let signature = model_signature(&connection, &model, dimension);
    let mut build_id: Option<String> = None;
    let needs_build = status.exists
        && status
            .signature
            .as_deref()
            .is_some_and(|existing| existing != signature);
    if needs_build {
        let existing_build = runtime.building.clone();
        match existing_build {
            Some(id)
                if status.building.as_ref().is_some_and(|b| {
                    b.build_id == id && b.signature == signature && b.dimension == dimension
                }) =>
            {
                build_id = Some(id);
            }
            _ => {
                if let Some(old) = runtime.building.clone() {
                    let _ = broker_post_value(
                        state,
                        "/api/v1/index/build/discard",
                        &json!({ "dataset": dataset_name, "buildId": old }),
                    )
                    .await;
                }
                match broker_post_value(
                    state,
                    "/api/v1/index/build/start",
                    &json!({ "dataset": dataset_name, "signature": signature, "dimension": dimension }),
                )
                .await
                {
                    Ok(value) => match value.get("buildId").and_then(|v| v.as_str()) {
                        Some(id) => {
                            build_id = Some(id.to_string());
                            set_runtime(state, key, |runtime| {
                                runtime.building = Some(id.to_string());
                            });
                        }
                        None => {
                            let runtime = set_runtime(state, key, |runtime| {
                                runtime.phase = "paused".to_string();
                                runtime.reason = Some("broker did not return a build id".into());
                            });
                            return CycleOutcome {
                                dataset: key.to_string(),
                                phase: runtime.phase,
                                reason: runtime.reason,
                                ..Default::default()
                            };
                        }
                    },
                    Err(message) => {
                        let runtime = set_runtime(state, key, |runtime| {
                            runtime.phase = "paused".to_string();
                            runtime.reason = Some(message.clone());
                            runtime.last_error = Some(message);
                        });
                        return CycleOutcome {
                            dataset: key.to_string(),
                            phase: runtime.phase,
                            reason: runtime.reason,
                            ..Default::default()
                        };
                    }
                }
            }
        }
    } else if let Some(old) = runtime.building.clone() {
        // Reverted to the current model while an old build was still open:
        // discard the orphaned build in the broker as well as locally.
        let _ = broker_post_value(
            state,
            "/api/v1/index/build/discard",
            &json!({ "dataset": dataset_name, "buildId": old }),
        )
        .await;
        set_runtime(state, key, |runtime| runtime.building = None);
    }

    let mut tokens_used = status.tokens_this_month;
    let cap = settings.monthly_token_cap;
    if let Some(cap) = cap {
        if tokens_used >= cap {
            let runtime = set_runtime(state, key, |runtime| {
                runtime.phase = "paused".to_string();
                runtime.reason = Some("monthly token cap reached".to_string());
                runtime.dirty = false;
            });
            return CycleOutcome {
                dataset: key.to_string(),
                phase: runtime.phase,
                reason: runtime.reason,
                ..Default::default()
            };
        }
    }

    let active_build = build_id;
    let reason_for_failure = |message: String, runtime: &mut RuntimeState, base: u64| {
        runtime.consecutive_failures += 1;
        let exponent = runtime.consecutive_failures.saturating_sub(1).min(10);
        let delay = base.saturating_mul(1u64 << exponent).min(3600);
        runtime.phase = "paused".to_string();
        runtime.reason = Some(message.clone());
        runtime.last_error = Some(message);
        runtime.backoff_until = Some(Utc::now() + chrono::Duration::seconds(delay as i64));
    };

    let mut scanned = 0u64;
    let mut embedded_total = 0u64;
    let mut attempts = 0usize;
    let sync_loop = 'sync_loop: loop {
        attempts += 1;
        if attempts > 10_000 {
            break Err("indexing did not converge within the iteration bound".to_string());
        }
        let mut payload = index_settings_payload(&settings, &signature, dimension);
        payload["dataset"] = json!(dataset_name);
        if let Some(build) = &active_build {
            payload["buildId"] = json!(build);
        }
        let sync_value = match broker_post_value(state, "/api/v1/index/sync", &payload).await {
            Ok(value) => value,
            Err(message) => break Err(message),
        };
        let sync: BrokerSync = match serde_json::from_value(sync_value) {
            Ok(sync) => sync,
            Err(e) => break Err(format!("decoding sync response: {e}")),
        };
        scanned += sync.scanned;
        set_runtime(state, key, |runtime| {
            runtime.phase = "scanning".to_string();
            runtime.dirty = false;
        });
        if sync.cap_reached {
            let runtime = set_runtime(state, key, |runtime| {
                runtime.phase = "cap_reached".to_string();
                runtime.reason = Some("chunk cap reached; embeddings stopped".to_string());
                runtime.last_error = Some("chunk cap reached; embeddings stopped".to_string());
            });
            return CycleOutcome {
                dataset: key.to_string(),
                phase: runtime.phase,
                reason: runtime.reason,
                indexed_files: 0,
                chunks: sync.chunks,
                embedded: 0,
                scanned,
            };
        }

        // Embed pending chunks in bounded batches.
        let cap_hit = false;
        loop {
            let mut pending_payload = json!({ "dataset": dataset_name, "limit": EMBED_BATCH });
            if let Some(build) = &active_build {
                pending_payload["buildId"] = json!(build);
            }
            let pending_value =
                match broker_post_value(state, "/api/v1/index/pending", &pending_payload).await {
                    Ok(value) => value,
                    Err(message) => {
                        break 'sync_loop Err(message);
                    }
                };
            let pending: BrokerPending = match serde_json::from_value(pending_value) {
                Ok(pending) => pending,
                Err(e) => break 'sync_loop Err(format!("decoding pending chunks: {e}")),
            };
            if pending.cap_reached {
                let runtime = set_runtime(state, key, |runtime| {
                    runtime.phase = "cap_reached".to_string();
                    runtime.reason = Some("chunk cap reached; embeddings stopped".to_string());
                });
                return CycleOutcome {
                    dataset: key.to_string(),
                    phase: runtime.phase,
                    reason: runtime.reason,
                    chunks: sync.chunks,
                    embedded: embedded_total,
                    scanned,
                    ..Default::default()
                };
            }
            if pending.chunks.is_empty() {
                break;
            }
            let (batch, batch_tokens, partial) = if let Some(cap) = cap {
                let remaining = cap.saturating_sub(tokens_used);
                if remaining == 0 {
                    let runtime = set_runtime(state, key, |runtime| {
                        runtime.phase = "paused".to_string();
                        runtime.reason = Some("monthly token cap reached".to_string());
                        runtime.backoff_until = None;
                    });
                    return CycleOutcome {
                        dataset: key.to_string(),
                        phase: runtime.phase,
                        reason: runtime.reason,
                        chunks: sync.chunks,
                        embedded: embedded_total,
                        scanned,
                        ..Default::default()
                    };
                }
                let mut selected = Vec::new();
                let mut tokens = 0u64;
                for chunk in pending.chunks.iter() {
                    let chunk_tokens = chunk.tokens.max(1) as u64;
                    if tokens + chunk_tokens > remaining {
                        break;
                    }
                    tokens += chunk_tokens;
                    selected.push(chunk.clone());
                }
                if selected.is_empty() {
                    let runtime = set_runtime(state, key, |runtime| {
                        runtime.phase = "paused".to_string();
                        runtime.reason = Some("monthly token cap reached".to_string());
                    });
                    return CycleOutcome {
                        dataset: key.to_string(),
                        phase: runtime.phase,
                        reason: runtime.reason,
                        chunks: sync.chunks,
                        embedded: embedded_total,
                        scanned,
                        ..Default::default()
                    };
                }
                let partial = selected.len() < pending.chunks.len() || tokens >= remaining;
                (selected, tokens, partial)
            } else {
                let tokens: u64 = pending
                    .chunks
                    .iter()
                    .map(|chunk| chunk.tokens.max(1) as u64)
                    .sum();
                (pending.chunks.clone(), tokens, false)
            };

            if let Some((phase, message)) = embedding_cycle_stop_reason(
                state,
                key,
                &dataset_name,
                &settings,
                &connection,
                &started_endpoint,
            ) {
                if let Some(build) = active_build.clone() {
                    let _ = broker_post_value(
                        state,
                        "/api/v1/index/build/discard",
                        &json!({ "dataset": dataset_name, "buildId": build }),
                    )
                    .await;
                    set_runtime(state, key, |runtime| runtime.building = None);
                }
                let runtime = set_runtime(state, key, |runtime| {
                    runtime.phase = phase.to_string();
                    runtime.reason = Some(message.clone());
                    if phase == "paused" {
                        runtime.last_error = Some(message);
                    }
                    runtime.dirty = false;
                });
                return CycleOutcome {
                    dataset: key.to_string(),
                    phase: runtime.phase,
                    reason: runtime.reason,
                    chunks: sync.chunks,
                    embedded: embedded_total,
                    scanned,
                    ..Default::default()
                };
            }

            let vectors = match embed_batch(state, &connection, &model, dimension, &batch).await {
                Ok(vectors) => vectors,
                Err(message) => {
                    let base = state.rag.backoff_base_secs();
                    let previously_alerted = runtime_for_key(state, key).alert_sent;
                    let runtime = set_runtime(state, key, |runtime| {
                        reason_for_failure(message.clone(), runtime, base);
                        if !previously_alerted {
                            runtime.alert_sent = true;
                        }
                    });
                    if !previously_alerted {
                        state
                            .notify_job_failure("indexing", &dataset_name, &message)
                            .await;
                    }
                    let _ = runtime;
                    // Keep the old index searchable; a model-change build stays
                    // alongside it for retry after the provider recovers.
                    return CycleOutcome {
                        dataset: key.to_string(),
                        phase: "paused".to_string(),
                        reason: Some(message),
                        chunks: sync.chunks,
                        embedded: embedded_total,
                        scanned,
                        ..Default::default()
                    };
                }
            };
            let vector_records: Vec<serde_json::Value> = batch
                .iter()
                .zip(vectors)
                .map(|(chunk, vector)| json!({ "id": chunk.id, "vector": vector }))
                .collect();
            let mut vectors_payload = json!({
                "dataset": dataset_name,
                "vectors": vector_records,
                "tokens": batch_tokens,
            });
            if let Some(build) = &active_build {
                vectors_payload["buildId"] = json!(build);
            }
            let applied_value =
                match broker_post_value(state, "/api/v1/index/vectors", &vectors_payload).await {
                    Ok(value) => value,
                    Err(message) => break 'sync_loop Err(message),
                };
            let applied: BrokerVectors = match serde_json::from_value(applied_value) {
                Ok(applied) => applied,
                Err(e) => break 'sync_loop Err(format!("decoding vectors response: {e}")),
            };
            tokens_used = applied.tokens_this_month;
            embedded_total += applied.applied as u64;
            set_runtime(state, key, |runtime| {
                runtime.phase = "scanning".to_string();
                runtime.reason = None;
                runtime.last_success_at = Some(Utc::now());
                runtime.consecutive_failures = 0;
                runtime.alert_sent = false;
                runtime.backoff_until = None;
            });
            if partial {
                let runtime = set_runtime(state, key, |runtime| {
                    runtime.phase = "paused".to_string();
                    runtime.reason = Some("monthly token cap reached".to_string());
                });
                return CycleOutcome {
                    dataset: key.to_string(),
                    phase: runtime.phase,
                    reason: runtime.reason,
                    chunks: sync.chunks,
                    embedded: embedded_total,
                    scanned,
                    ..Default::default()
                };
            }
            if cap_hit {
                break;
            }
        }
        if !sync.more {
            break Ok(());
        }
    };

    if let Err(message) = sync_loop {
        if let Some(build) = active_build.clone() {
            let _ = broker_post_value(
                state,
                "/api/v1/index/build/discard",
                &json!({ "dataset": dataset_name, "buildId": build }),
            )
            .await;
            set_runtime(state, key, |runtime| runtime.building = None);
        }
        let runtime = set_runtime(state, key, |runtime| {
            runtime.phase = "paused".to_string();
            runtime.reason = Some(message.clone());
            runtime.last_error = Some(message.clone());
            runtime.dirty = false;
        });
        return CycleOutcome {
            dataset: key.to_string(),
            phase: runtime.phase,
            reason: runtime.reason,
            embedded: embedded_total,
            scanned,
            ..Default::default()
        };
    }

    if let Some(build) = active_build {
        match broker_post_value(
            state,
            "/api/v1/index/build/swap",
            &json!({ "dataset": dataset_name, "buildId": build }),
        )
        .await
        {
            Ok(_) => {
                set_runtime(state, key, |runtime| runtime.building = None);
            }
            Err(message) => {
                let runtime = set_runtime(state, key, |runtime| {
                    runtime.phase = "paused".to_string();
                    runtime.reason = Some(message.clone());
                    runtime.last_error = Some(message);
                });
                return CycleOutcome {
                    dataset: key.to_string(),
                    phase: runtime.phase,
                    reason: runtime.reason,
                    embedded: embedded_total,
                    scanned,
                    ..Default::default()
                };
            }
        }
    }

    let final_status = broker_status(state, &dataset_name).await.ok();
    let runtime = set_runtime(state, key, |runtime| {
        runtime.phase = if final_status.as_ref().is_some_and(|s| s.cap_reached) {
            "cap_reached".to_string()
        } else {
            "idle".to_string()
        };
        runtime.reason = final_status
            .as_ref()
            .and_then(|s| s.fallback.clone())
            .or_else(|| runtime.reason.clone());
        if runtime.phase == "idle" {
            runtime.reason = None;
        }
        runtime.last_scan_at = Some(Utc::now());
        runtime.dirty = false;
    });
    CycleOutcome {
        dataset: key.to_string(),
        phase: runtime.phase,
        reason: runtime.reason,
        indexed_files: final_status
            .as_ref()
            .map(|s| s.counts.indexed_files)
            .unwrap_or(0),
        chunks: final_status.as_ref().map(|s| s.counts.chunks).unwrap_or(0),
        embedded: embedded_total,
        scanned,
    }
}

/// Run one cycle across every enabled dataset, one at a time (FR-RAG-13).
pub async fn run_cycle(state: &Arc<AppState>) -> Vec<CycleOutcome> {
    let _ = state.rag.dirty_datasets();
    let settings = state.node_settings.ai();
    let mut keys: Vec<String> = settings
        .datasets
        .iter()
        .filter(|settings| settings.enabled)
        .map(|settings| settings.dataset.clone())
        .collect();
    keys.sort();
    let mut outcomes = Vec::new();
    for key in keys {
        outcomes.push(run_dataset(state, &key).await);
    }
    outcomes
}

/// Background loop: hourly rescan, immediate wake on browser changes
/// (FR-RAG-13) and resume of unfinished work after restart.
pub async fn run_loop(state: Arc<AppState>) {
    let interval = Duration::from_secs(RagManager::rescan_secs());
    loop {
        let outcomes = run_cycle(&state).await;
        for outcome in outcomes {
            if outcome.phase == "paused" || outcome.phase == "cap_reached" {
                tracing::warn!(
                    "indexing for {} is {}: {}",
                    outcome.dataset,
                    outcome.phase,
                    outcome.reason.as_deref().unwrap_or("unknown reason")
                );
            }
        }
        // If a change arrived while the cycle ran, rescan immediately.
        if !state.rag.dirty_datasets().is_empty() {
            continue;
        }
        tokio::select! {
            _ = state.rag.notified() => {}
            _ = tokio::time::sleep(interval) => {}
        }
    }
}

/// File-browser mutation hook (FR-FILE-13): wake the indexer for a dataset.
pub fn notify_browser_change(state: &AppState, dataset_name: &str) {
    // Notify by name and by stored GUID key (settings are keyed by GUID).
    state.rag.notify_change(dataset_name);
    let settings = state.node_settings.ai();
    for entry in settings.datasets {
        if entry.enabled && entry.dataset == dataset_name {
            state.rag.notify_change(&entry.dataset);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{Pool, PoolHealth, PoolScan};
    use crate::node_settings::{AiProvider, CloudConsent};

    fn pool(free: &str) -> Pool {
        Pool {
            name: "tank".into(),
            size: "10T".into(),
            alloc: "5T".into(),
            free: free.into(),
            health: "ONLINE".into(),
            ..Default::default()
        }
    }

    fn health(function: &str, in_progress: bool) -> PoolHealth {
        PoolHealth {
            name: "tank".into(),
            state: "ONLINE".into(),
            scan_status: Some(PoolScan {
                function: function.into(),
                state: "in progress".into(),
                in_progress,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn load_control_pauses_for_scrub_resilver_and_low_free_space() {
        let plenty = pool("4.83T");
        assert!(load_pause_reason(Some(&plenty), None, 1 << 30).is_none());
        assert!(
            load_pause_reason(Some(&plenty), Some(&health("scrub", true)), 1 << 30)
                .unwrap()
                .contains("scrub")
        );
        assert!(
            load_pause_reason(Some(&plenty), Some(&health("resilver", true)), 1 << 30)
                .unwrap()
                .contains("resilver")
        );
        assert!(load_pause_reason(Some(&plenty), Some(&health("scrub", false)), 1 << 30).is_none());
        let low = pool("512M");
        assert!(load_pause_reason(Some(&low), None, 1 << 30)
            .unwrap()
            .contains("low free space"));
        assert!(load_pause_reason(None, None, 1 << 30).is_none());
    }

    fn cloud_test_connection(id: &str, provider: AiProvider, base_url: &str) -> AiConnection {
        AiConnection {
            id: id.into(),
            name: "Test".into(),
            provider,
            base_url: base_url.into(),
            embedding_model: "text-embedding-3-small".into(),
            embedding_dimension: Some(1536),
            answer_model: "gpt-6-luna".into(),
            private_network: false,
            enabled: true,
            has_api_key: true,
        }
    }

    #[test]
    fn consent_matches_provider_and_dataset_and_rejects_provider_change() {
        let mut connection = AiConnection {
            id: "aic-1".into(),
            name: "OpenAI".into(),
            provider: AiProvider::Openai,
            base_url: "https://api.openai.com/v1".into(),
            embedding_model: "text-embedding-3-small".into(),
            embedding_dimension: Some(1536),
            answer_model: "gpt-6-luna".into(),
            private_network: false,
            enabled: true,
            has_api_key: true,
        };
        let consent = CloudConsent {
            provider: AiProvider::Openai,
            connection_id: "aic-1".into(),
            dataset: "g-docs".into(),
            dataset_name: "tank/docs".into(),
            accepted_at: Some(Utc::now()),
        };
        assert!(consent_valid(
            Some(&consent),
            &connection,
            "g-docs",
            "tank/docs"
        ));
        assert!(!consent_valid(
            Some(&consent),
            &connection,
            "g-other",
            "tank/docs"
        ));
        assert!(!consent_valid(None, &connection, "g-docs", "tank/docs"));
        connection.provider = AiProvider::Mistral;
        assert!(
            !consent_valid(Some(&consent), &connection, "g-docs", "tank/docs"),
            "changing provider must require a new consent"
        );
        // Consent is bound to the connection id, not just the provider enum.
        connection.provider = AiProvider::Openai;
        let mut other_connection = connection.clone();
        other_connection.id = "aic-2".into();
        assert!(
            !consent_valid(Some(&consent), &other_connection, "g-docs", "tank/docs"),
            "another connection with the same provider needs its own consent"
        );
        connection.provider = AiProvider::Openai;
        connection.private_network = true;
        // A public URL with a private-network flag is still cloud, not local.
        assert_eq!(connection_scope(&connection), "cloud");
        connection.provider = AiProvider::Ollama;
        assert_eq!(connection_scope(&connection), "cloud");
        connection.base_url = "http://10.20.30.50:11434/v1".into();
        assert_eq!(connection_scope(&connection), "local");
        connection.provider = AiProvider::Openai;
        assert_eq!(connection_scope(&connection), "cloud");
    }

    #[test]
    fn answer_consent_requires_the_same_connection_and_separate_custom_connections() {
        let embedding = cloud_test_connection(
            "aic-custom-a",
            AiProvider::Custom,
            "https://custom-a.example.com/v1",
        );
        let answer = cloud_test_connection(
            "aic-custom-b",
            AiProvider::Custom,
            "https://custom-b.example.com/v1",
        );
        let embedding_consent = CloudConsent {
            provider: AiProvider::Custom,
            connection_id: "aic-custom-a".into(),
            dataset: "g-docs".into(),
            dataset_name: "tank/docs".into(),
            accepted_at: Some(Utc::now()),
        };
        let mut settings = DatasetIndexSettings {
            dataset: "g-docs".into(),
            enabled: true,
            embedding_connection_id: embedding.id.clone(),
            answer_connection_id: answer.id.clone(),
            cloud_consent: Some(embedding_consent.clone()),
            ..Default::default()
        };
        assert!(connection_consent_ok(
            &settings,
            &embedding,
            "g-docs",
            "tank/docs"
        ));
        // The embedding consent for custom-a does not cover custom-b even
        // though both use the Custom provider enum.
        assert!(!answer_connection_consent_ok(
            &settings,
            &answer,
            "g-docs",
            "tank/docs"
        ));
        // The same connection id is covered by the embedding consent.
        settings.answer_connection_id = embedding.id.clone();
        assert!(answer_connection_consent_ok(
            &settings,
            &embedding,
            "g-docs",
            "tank/docs"
        ));
        // A dedicated answer consent for custom-b covers only custom-b.
        settings.answer_connection_id = answer.id.clone();
        settings.answer_cloud_consent = Some(CloudConsent {
            provider: AiProvider::Custom,
            connection_id: answer.id.clone(),
            dataset: "g-docs".into(),
            dataset_name: "tank/docs".into(),
            accepted_at: Some(Utc::now()),
        });
        assert!(answer_connection_consent_ok(
            &settings,
            &answer,
            "g-docs",
            "tank/docs"
        ));
        assert!(!consent_valid(
            settings.answer_cloud_consent.as_ref(),
            &embedding,
            "g-docs",
            "tank/docs"
        ));
    }

    #[test]
    fn indexing_cycle_revalidation_stops_on_consent_revocation_or_endpoint_change() {
        let mut state = AppState::for_test("test-secret");
        state.ai_net.node_ip = Some("10.20.30.38".parse().unwrap());
        state.ai_net.private_cidrs = vec!["10.20.30.0/24".parse().unwrap()];
        let connection = AiConnection {
            id: "aic-1".into(),
            name: "Custom".into(),
            provider: AiProvider::Custom,
            base_url: "https://api.example.com/v1".into(),
            embedding_model: "embed".into(),
            embedding_dimension: Some(3),
            answer_model: "answer".into(),
            private_network: false,
            enabled: true,
            has_api_key: false,
        };
        let consent = CloudConsent {
            provider: AiProvider::Custom,
            connection_id: "aic-1".into(),
            dataset: "g-docs".into(),
            dataset_name: "tank/docs".into(),
            accepted_at: Some(Utc::now()),
        };
        let settings = DatasetIndexSettings {
            dataset: "g-docs".into(),
            enabled: true,
            embedding_connection_id: "aic-1".into(),
            embedding_model: "embed".into(),
            cloud_consent: Some(consent),
            ..Default::default()
        };
        state
            .node_settings
            .update_ai(crate::node_settings::AiSettings {
                connections: vec![connection.clone()],
                datasets: vec![settings.clone()],
            })
            .unwrap();
        let endpoint = normalized_connection_endpoint(&state, &connection).unwrap();
        assert_eq!(
            embedding_cycle_stop_reason(
                &state,
                "g-docs",
                "tank/docs",
                &settings,
                &connection,
                &endpoint,
            ),
            None
        );

        // Consent revocation is detected immediately.
        let mut revoked = settings.clone();
        revoked.cloud_consent = None;
        state
            .node_settings
            .update_ai_dataset(revoked.clone())
            .unwrap();
        let stop = embedding_cycle_stop_reason(
            &state,
            "g-docs",
            "tank/docs",
            &settings,
            &connection,
            &endpoint,
        )
        .expect("revoked consent must stop the cycle");
        assert_eq!(stop.0, "paused");
        assert!(stop.1.contains("consent"), "{}", stop.1);
        state
            .node_settings
            .update_ai_dataset(settings.clone())
            .unwrap();

        // A changed connection endpoint stops the cycle.
        let mut changed = connection.clone();
        changed.base_url = "https://api2.example.com/v1".into();
        state
            .node_settings
            .update_ai(crate::node_settings::AiSettings {
                connections: vec![changed],
                datasets: vec![settings.clone()],
            })
            .unwrap();
        let stop = embedding_cycle_stop_reason(
            &state,
            "g-docs",
            "tank/docs",
            &settings,
            &connection,
            &endpoint,
        )
        .expect("changed endpoint must stop the cycle");
        assert!(stop.1.contains("endpoint"), "{}", stop.1);
        state
            .node_settings
            .update_ai(crate::node_settings::AiSettings {
                connections: vec![connection.clone()],
                datasets: vec![settings.clone()],
            })
            .unwrap();

        // Disabling the dataset stops the cycle.
        let mut disabled = settings.clone();
        disabled.enabled = false;
        state.node_settings.update_ai_dataset(disabled).unwrap();
        let stop = embedding_cycle_stop_reason(
            &state,
            "g-docs",
            "tank/docs",
            &settings,
            &connection,
            &endpoint,
        )
        .expect("disabled dataset must stop the cycle");
        assert_eq!(stop.0, "disabled");
    }

    #[test]
    fn browser_change_marks_dirty_and_notifies() {
        let manager = RagManager::new();
        manager.notify_change("tank/docs");
        assert_eq!(manager.dirty_datasets(), vec!["tank/docs".to_string()]);
        assert!(manager.dirty_datasets().is_empty());
    }

    #[test]
    fn encrypted_dataset_detection_and_warning_text() {
        let mut dataset = crate::agent::Dataset {
            encryption: "off".into(),
            ..Default::default()
        };
        assert!(!dataset_encrypted(&dataset));
        dataset.encryption = "aes-256-gcm".into();
        assert!(dataset_encrypted(&dataset));
        assert!(ENCRYPTED_WARNING.contains("encrypted"));
        assert!(ENCRYPTED_WARNING.contains("leave"));
    }
}
