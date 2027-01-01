//! Admin per-dataset indexing handlers and views (FR-RAG-05/06, C2).
//!
//! All routes are admin-only and audited by the generic middleware. Responses
//! never include API keys; dry scans report counts/sizes/estimated tokens and
//! never a price. Cloud consent is recorded as an explicit `ai.index.consent`
//! audit record naming the provider and dataset.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::ai;
use crate::auth::UserInfo;
use crate::json;
use crate::node_settings::{
    normalize_dataset_index_settings, CloudConsent, DatasetIndexSettings,
    DEFAULT_INDEX_MAX_FILE_BYTES, OCR_LANGUAGES,
};
use crate::rag::{
    broker_delete_index, broker_status, consent_valid, dataset_encrypted,
    effective_embedding_model, BrokerStatus, ENCRYPTED_WARNING,
};
use crate::state::AppState;

fn err(status: StatusCode, message: impl Into<String>) -> Response {
    json(status, json!({ "error": message.into() }))
}

fn reject_mcp(user: &UserInfo) -> Result<(), Response> {
    if user.username.starts_with("mcp:") {
        return Err(err(
            StatusCode::FORBIDDEN,
            "MCP tokens cannot manage AI indexing settings",
        ));
    }
    Ok(())
}

async fn read_body<T: serde::de::DeserializeOwned>(body: Body) -> Result<T, Response> {
    let bytes = axum::body::to_bytes(body, 1 << 20)
        .await
        .map_err(|_| err(StatusCode::BAD_REQUEST, "invalid request body"))?;
    serde_json::from_slice(&bytes).map_err(|_| err(StatusCode::BAD_REQUEST, "invalid request body"))
}

async fn read_optional_body<T: serde::de::DeserializeOwned + Default>(
    body: Body,
) -> Result<T, Response> {
    let bytes = axum::body::to_bytes(body, 1 << 20)
        .await
        .map_err(|_| err(StatusCode::BAD_REQUEST, "invalid request body"))?;
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(T::default());
    }
    serde_json::from_slice(&bytes).map_err(|_| err(StatusCode::BAD_REQUEST, "invalid request body"))
}

fn load_settings(state: &AppState) -> Result<crate::node_settings::AiSettings, Response> {
    state
        .node_settings
        .require_loaded()
        .map_err(|e| err(StatusCode::SERVICE_UNAVAILABLE, e))?;
    Ok(state.node_settings.ai())
}

fn dataset_id(dataset: &crate::agent::Dataset) -> String {
    if dataset.guid.trim().is_empty() {
        dataset.name.clone()
    } else {
        dataset.guid.clone()
    }
}

async fn resolve_dataset(
    state: &AppState,
    id: &str,
) -> Result<(crate::agent::Dataset, String), Response> {
    let Some(agent) = state.agent.as_ref() else {
        return Err(err(
            StatusCode::SERVICE_UNAVAILABLE,
            "the agent is unavailable; datasets cannot be resolved",
        ));
    };
    let datasets = agent.list_datasets().await.map_err(|e| {
        err(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("the agent is unavailable; datasets cannot be resolved: {e}"),
        )
    })?;
    for dataset in datasets {
        let key = dataset_id(&dataset);
        if key == id || dataset.name == id {
            return Ok((dataset, key));
        }
    }
    Err(err(StatusCode::NOT_FOUND, "dataset not found"))
}

pub(crate) fn settings_for(
    ai: &crate::node_settings::AiSettings,
    key: &str,
    name: &str,
) -> DatasetIndexSettings {
    ai.datasets
        .iter()
        .find(|entry| entry.dataset == key || entry.dataset == name)
        .cloned()
        .unwrap_or_else(|| DatasetIndexSettings {
            dataset: key.to_string(),
            ..Default::default()
        })
}

pub(crate) fn display_name(state: &AppState, dataset: &crate::agent::Dataset) -> String {
    let shares = state.shares.lock().unwrap().list();
    shares
        .iter()
        .find(|share| {
            let path = share.path.trim().trim_end_matches('/');
            !path.is_empty()
                && (path == dataset.mountpoint.trim().trim_end_matches('/')
                    || path == dataset.name.as_str())
        })
        .map(|share| share.name.clone())
        .or_else(|| dataset.name.rsplit('/').next().map(str::to_string))
        .unwrap_or_else(|| dataset.name.clone())
}

fn connection_view_json(
    connection: &crate::node_settings::AiConnection,
    config: &crate::ai::AiNetConfig,
) -> Value {
    serde_json::to_value(ai::connection_view_with_config(connection, config)).unwrap_or(Value::Null)
}

fn settings_json(
    settings: &DatasetIndexSettings,
    connection: Option<&crate::node_settings::AiConnection>,
    answer_connection: Option<&crate::node_settings::AiConnection>,
    dataset_name: &str,
    key: &str,
    config: &crate::ai::AiNetConfig,
) -> Value {
    let scope =
        connection.map(|connection| crate::rag::connection_scope_with_config(connection, config));
    let consent_required = settings.enabled
        && scope.as_deref() == Some("cloud")
        && !connection.is_some_and(|connection| {
            consent_valid(
                settings.cloud_consent.as_ref(),
                connection,
                key,
                dataset_name,
            )
        });
    let provider = connection.map(|c| c.provider);
    let provider_label = connection.map(|c| ai::preset_for(c.provider).label);
    let answer_consent_required = settings.enabled
        && answer_connection.is_some_and(|answer| {
            !crate::rag::answer_connection_consent_ok_with_config(
                settings,
                answer,
                key,
                dataset_name,
                config,
            )
        });
    json!({
        "dataset": settings.dataset,
        "enabled": settings.enabled,
        "embeddingConnectionId": settings.embedding_connection_id,
        "embeddingModel": settings.embedding_model,
        "answerConnectionId": settings.answer_connection_id,
        "answerModel": settings.answer_model,
        "ocrLanguages": settings.ocr_languages,
        "excludedFolders": settings.excluded_folders,
        "maxFileBytes": if settings.max_file_bytes == 0 { DEFAULT_INDEX_MAX_FILE_BYTES } else { settings.max_file_bytes },
        "monthlyTokenCap": settings.monthly_token_cap,
        "cloudConsent": settings.cloud_consent,
        "answerCloudConsent": settings.answer_cloud_consent,
        "scope": scope,
        "provider": provider,
        "providerLabel": provider_label,
        "consentRequired": consent_required,
        "answerConsentRequired": answer_consent_required,
    })
}

async fn dataset_view(
    state: &Arc<AppState>,
    ai_settings: &crate::node_settings::AiSettings,
    dataset: &crate::agent::Dataset,
) -> Value {
    let key = dataset_id(dataset);
    let settings = settings_for(ai_settings, &key, &dataset.name);
    let connection = ai_settings
        .connections
        .iter()
        .find(|connection| connection.id == settings.embedding_connection_id);
    let answer_connection = ai_settings
        .connections
        .iter()
        .find(|connection| connection.id == settings.answer_connection_id);
    let runtime = state.rag.get(&key);
    let (index, status_error) = match broker_status(state, &dataset.name).await {
        Ok(status) => (Some(status), None),
        Err(message) => (None, Some(message)),
    };
    let read_only = index
        .as_ref()
        .map(|status| status.read_only)
        .unwrap_or(false);
    let encrypted = dataset_encrypted(dataset);
    json!({
        "dataset": key,
        "guid": key,
        "name": dataset.name,
        "displayName": display_name(state, dataset),
        "mountpoint": dataset.mountpoint,
        "encrypted": encrypted,
        "encryptedWarning": if encrypted { Some(ENCRYPTED_WARNING) } else { None },
        "readOnly": read_only,
        "settings": settings_json(
            &settings,
            connection,
            answer_connection,
            &dataset.name,
            &key,
            &state.ai_net,
        ),
        "enabled": settings.enabled,
        "scope": connection.map(|connection| {
            crate::rag::connection_scope_with_config(connection, &state.ai_net)
        }),
        "runtime": runtime,
        "index": index,
        "statusError": status_error,
    })
}

/// `GET /api/ai/datasets` — datasets, indexing settings, runtime and status.
pub async fn datasets_get(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
) -> Response {
    if let Err(response) = reject_mcp(&user) {
        return response;
    }
    let ai_settings = match load_settings(&state) {
        Ok(settings) => settings,
        Err(response) => return response,
    };
    let Some(agent) = state.agent.as_ref() else {
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "the agent is unavailable; datasets cannot be resolved",
        );
    };
    let datasets = match agent.list_datasets().await {
        Ok(datasets) => datasets,
        Err(e) => {
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("the agent is unavailable; datasets cannot be resolved: {e}"),
            )
        }
    };
    let mut views = Vec::new();
    for dataset in &datasets {
        views.push(dataset_view(&state, &ai_settings, dataset).await);
    }
    let connections: Vec<Value> = ai_settings
        .connections
        .iter()
        .map(|connection| connection_view_json(connection, &state.ai_net))
        .collect();
    let languages: Vec<Value> = OCR_LANGUAGES
        .iter()
        .map(|(code, label)| {
            json!({
                "code": code,
                "label": label,
                "default": *code == crate::node_settings::DEFAULT_OCR_LANGUAGE,
            })
        })
        .collect();
    json(
        StatusCode::OK,
        json!({
            "datasets": views,
            "connections": connections,
            "ocrLanguages": languages,
            "defaults": {
                "maxFileBytes": DEFAULT_INDEX_MAX_FILE_BYTES,
                "ocrLanguages": [crate::node_settings::DEFAULT_OCR_LANGUAGE],
            },
        }),
    )
}

/// `GET /api/ai/datasets/{id}` — one dataset view.
pub async fn dataset_get(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
    Path(id): Path<String>,
) -> Response {
    if let Err(response) = reject_mcp(&user) {
        return response;
    }
    let ai_settings = match load_settings(&state) {
        Ok(settings) => settings,
        Err(response) => return response,
    };
    let (dataset, _key) = match resolve_dataset(&state, &id).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let view = dataset_view(&state, &ai_settings, &dataset).await;
    json(StatusCode::OK, view)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DatasetUpdateBody {
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    embedding_connection_id: String,
    #[serde(default)]
    embedding_model: String,
    #[serde(default)]
    answer_connection_id: String,
    #[serde(default)]
    answer_model: String,
    #[serde(default = "default_ocr")]
    ocr_languages: Vec<String>,
    #[serde(default)]
    excluded_folders: Vec<String>,
    #[serde(default = "default_max_file")]
    max_file_bytes: u64,
    #[serde(default)]
    monthly_token_cap: Option<u64>,
    #[serde(default)]
    accept_cloud_consent: bool,
    #[serde(default)]
    delete_index: bool,
}

fn default_ocr() -> Vec<String> {
    vec![crate::node_settings::DEFAULT_OCR_LANGUAGE.to_string()]
}

fn default_max_file() -> u64 {
    DEFAULT_INDEX_MAX_FILE_BYTES
}

async fn record_consent_audit(
    state: &Arc<AppState>,
    key: &str,
    dataset_name: &str,
    connection: &crate::node_settings::AiConnection,
    consent: &CloudConsent,
    purpose: &str,
) -> Result<(), String> {
    let pending = crate::audit::Pending::system(
        "naslos-api",
        "ai.index.consent",
        Some(key.to_string()),
        json!({
            "provider": connection.provider,
            "connectionId": connection.id,
            "dataset": dataset_name,
            "datasetGuid": key,
            "purpose": purpose,
            "acceptedAt": consent.accepted_at.map(|at| at.to_rfc3339()),
        }),
    );
    let pending = state.audit.begin_async(pending).await.inspect_err(|e| {
        if state.audit.note_write_failure(e) {
            crate::audit::spawn_degraded_alert(state.clone(), e.clone());
        }
    })?;
    state
        .audit
        .finish_async(&pending, 200)
        .await
        .inspect_err(|e| {
            if state.audit.note_write_failure(e) {
                crate::audit::spawn_degraded_alert(state.clone(), e.clone());
            }
        })
}

/// `PUT /api/ai/datasets/{id}` — save indexing settings, consent and index
/// deletion/disable (FR-RAG-05/06).
pub async fn dataset_put(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
    Path(id): Path<String>,
    body: Body,
) -> Response {
    if let Err(response) = reject_mcp(&user) {
        return response;
    }
    let input: DatasetUpdateBody = match read_body(body).await {
        Ok(input) => input,
        Err(response) => return response,
    };
    let ai_settings = match load_settings(&state) {
        Ok(settings) => settings,
        Err(response) => return response,
    };
    let (dataset, key) = match resolve_dataset(&state, &id).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    if dataset.name.trim().is_empty() {
        return err(StatusCode::NOT_FOUND, "dataset not found");
    }
    let existing = settings_for(&ai_settings, &key, &dataset.name);
    if input.delete_index && input.enabled {
        return err(
            StatusCode::BAD_REQUEST,
            "deleteIndex is only allowed when disabling indexing",
        );
    }

    // Validate structure/formats first.
    let mut candidate = DatasetIndexSettings {
        dataset: key.clone(),
        enabled: input.enabled,
        embedding_connection_id: input.embedding_connection_id.trim().to_string(),
        embedding_model: input.embedding_model.trim().to_string(),
        answer_connection_id: input.answer_connection_id.trim().to_string(),
        answer_model: input.answer_model.trim().to_string(),
        ocr_languages: input.ocr_languages.clone(),
        excluded_folders: input.excluded_folders.clone(),
        max_file_bytes: input.max_file_bytes,
        monthly_token_cap: input.monthly_token_cap,
        cloud_consent: None,
        answer_cloud_consent: None,
    };
    candidate = match normalize_dataset_index_settings(candidate) {
        Ok(settings) => settings,
        Err(message) => return err(StatusCode::BAD_REQUEST, message),
    };

    let embedding_connection = ai_settings
        .connections
        .iter()
        .find(|connection| connection.id == candidate.embedding_connection_id)
        .cloned();
    if input.enabled {
        let Some(connection) = embedding_connection.as_ref() else {
            return err(
                StatusCode::BAD_REQUEST,
                "an embedding connection is required to enable indexing",
            );
        };
        if !connection.enabled {
            return err(
                StatusCode::BAD_REQUEST,
                "the selected embedding connection is disabled",
            );
        }
        if connection.embedding_dimension.unwrap_or(0) == 0 {
            return err(
                StatusCode::BAD_REQUEST,
                "the selected embedding connection has no embedding dimension",
            );
        }
        let model = effective_embedding_model(&candidate, connection);
        if model.trim().is_empty() {
            return err(
                StatusCode::BAD_REQUEST,
                "the selected embedding connection has no embedding model",
            );
        }
        candidate.embedding_model = model;
    } else if let Some(connection) = embedding_connection.as_ref() {
        candidate.embedding_model = effective_embedding_model(&candidate, connection);
    }

    let answer_connection = if !candidate.answer_connection_id.is_empty() {
        let Some(answer_connection) = ai_settings
            .connections
            .iter()
            .find(|connection| connection.id == candidate.answer_connection_id)
            .cloned()
        else {
            return err(
                StatusCode::BAD_REQUEST,
                "the selected answer connection does not exist",
            );
        };
        if !answer_connection.enabled {
            return err(
                StatusCode::BAD_REQUEST,
                "the selected answer connection is disabled",
            );
        }
        if candidate.answer_model.trim().is_empty() {
            candidate.answer_model = answer_connection.answer_model.trim().to_string();
        }
        if input.enabled && candidate.answer_model.trim().is_empty() {
            return err(
                StatusCode::BAD_REQUEST,
                "the selected answer connection has no answer model",
            );
        }
        Some(answer_connection)
    } else {
        candidate.answer_model.clear();
        None
    };

    let scope = embedding_connection
        .as_ref()
        .map(|connection| crate::rag::connection_scope_with_config(connection, &state.ai_net));
    let answer_scope = answer_connection
        .as_ref()
        .map(|connection| crate::rag::connection_scope_with_config(connection, &state.ai_net));
    let mut consent_changed = false;
    let mut answer_consent_changed = false;

    // Preserve an existing embedding consent only while it still covers the
    // currently selected provider and dataset; changing provider/locality
    // clears it so the admin is asked again.
    let mut consent = existing.cloud_consent.clone().filter(|consent| {
        embedding_connection
            .as_ref()
            .is_some_and(|connection| consent_valid(Some(consent), connection, &key, &dataset.name))
    });
    if candidate.enabled && scope.as_deref() == Some("cloud") {
        let connection = embedding_connection.as_ref().expect("checked above");
        if consent.is_none() {
            if !input.accept_cloud_consent {
                let label = ai::preset_for(connection.provider).label;
                return json(
                    StatusCode::CONFLICT,
                    json!({
                        "error": format!(
                            "cloud consent is required to index {} with {} (data leaves the encrypted boundary of the NAS)",
                            dataset.name, label
                        ),
                        "consentRequired": true,
                        "provider": connection.provider,
                        "providerLabel": label,
                        "dataset": dataset.name,
                        "datasetGuid": key,
                    }),
                );
            }
            let accepted = CloudConsent {
                provider: connection.provider,
                connection_id: connection.id.clone(),
                dataset: key.clone(),
                dataset_name: dataset.name.clone(),
                accepted_at: Some(chrono::Utc::now()),
            };
            consent = Some(accepted);
            consent_changed = true;
        }
    } else if scope.as_deref() != Some("cloud") {
        consent = None;
    }
    candidate.cloud_consent = consent;

    // Answer provider consent is independent of the embedding provider.
    // Reuse an existing embedding consent only when it already names the same
    // answer provider + dataset (backward-compatible); otherwise ask and
    // record a separate answer consent, clearing it when the answer provider
    // changes or becomes local.
    let mut answer_consent = existing
        .answer_cloud_consent
        .clone()
        .filter(|consent| {
            answer_connection.as_ref().is_some_and(|connection| {
                consent_valid(Some(consent), connection, &key, &dataset.name)
            })
        })
        .or_else(|| {
            existing.cloud_consent.clone().filter(|consent| {
                answer_connection.as_ref().is_some_and(|connection| {
                    connection.id == candidate.embedding_connection_id
                        && consent_valid(Some(consent), connection, &key, &dataset.name)
                })
            })
        });
    if candidate.enabled && answer_scope.as_deref() == Some("cloud") {
        let connection = answer_connection.as_ref().expect("checked above");
        if answer_consent.is_none() {
            if !input.accept_cloud_consent {
                let label = ai::preset_for(connection.provider).label;
                return json(
                    StatusCode::CONFLICT,
                    json!({
                        "error": format!(
                            "cloud consent is required to send questions and passages from {} to {} for answers",
                            dataset.name, label
                        ),
                        "consentRequired": true,
                        "provider": connection.provider,
                        "providerLabel": label,
                        "dataset": dataset.name,
                        "datasetGuid": key,
                        "answerConsentRequired": true,
                        "answerProvider": connection.provider,
                        "answerProviderLabel": label,
                    }),
                );
            }
            answer_consent = Some(CloudConsent {
                provider: connection.provider,
                connection_id: connection.id.clone(),
                dataset: key.clone(),
                dataset_name: dataset.name.clone(),
                accepted_at: Some(chrono::Utc::now()),
            });
            answer_consent_changed = true;
        }
    } else if answer_scope.as_deref() != Some("cloud") || answer_connection.is_none() {
        answer_consent = None;
    }
    candidate.answer_cloud_consent = answer_consent;

    // Read-only datasets are refused before enabling (FR-RAG-05).
    if input.enabled {
        match broker_status(&state, &dataset.name).await {
            Ok(status) if status.read_only => {
                return err(
                    StatusCode::CONFLICT,
                    "dataset is read-only; indexing is refused",
                )
            }
            Ok(_) => {}
            Err(message) => {
                return err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!("cannot verify the dataset before enabling indexing: {message}"),
                )
            }
        }
    }

    if consent_changed {
        if let (Some(connection), Some(consent)) = (
            embedding_connection.as_ref(),
            candidate.cloud_consent.as_ref(),
        ) {
            if let Err(message) = record_consent_audit(
                &state,
                &key,
                &dataset.name,
                connection,
                consent,
                "embedding",
            )
            .await
            {
                return err(StatusCode::SERVICE_UNAVAILABLE, message);
            }
        }
    }
    if answer_consent_changed {
        if let (Some(connection), Some(consent)) = (
            answer_connection.as_ref(),
            candidate.answer_cloud_consent.as_ref(),
        ) {
            if let Err(message) =
                record_consent_audit(&state, &key, &dataset.name, connection, consent, "answer")
                    .await
            {
                return err(StatusCode::SERVICE_UNAVAILABLE, message);
            }
        }
    }

    if let Err(message) = state.node_settings.update_ai_dataset(candidate.clone()) {
        return err(StatusCode::BAD_REQUEST, message);
    }

    if input.delete_index {
        if let Err(message) = broker_delete_index(&state, &dataset.name).await {
            return err(
                StatusCode::BAD_GATEWAY,
                format!("settings were saved, but deleting the index failed: {message}"),
            );
        }
        state.rag.remove(&key);
    }
    if !input.enabled {
        state.rag.update(&key, |runtime| {
            runtime.phase = "disabled".to_string();
            runtime.reason = None;
        });
    } else {
        state.rag.update(&key, |runtime| {
            runtime.phase = "scanning".to_string();
            runtime.reason = None;
            runtime.dirty = true;
        });
        state.rag.notify_change(&key);
    }

    let updated_ai = state.node_settings.ai();
    let view = dataset_view(&state, &updated_ai, &dataset).await;
    json(StatusCode::OK, view)
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DryScanBody {
    #[serde(default)]
    excluded_folders: Option<Vec<String>>,
    #[serde(default)]
    max_file_bytes: Option<u64>,
    #[serde(default)]
    ocr_languages: Option<Vec<String>>,
}

/// `POST /api/ai/datasets/{id}/dry-scan` — counts, size and estimated tokens
/// before enabling (never a price), with the encrypted-boundary warning.
pub async fn dataset_dry_scan(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
    Path(id): Path<String>,
    body: Body,
) -> Response {
    if let Err(response) = reject_mcp(&user) {
        return response;
    }
    let input: DryScanBody = match read_optional_body(body).await {
        Ok(input) => input,
        Err(response) => return response,
    };
    let ai_settings = match load_settings(&state) {
        Ok(settings) => settings,
        Err(response) => return response,
    };
    let (dataset, key) = match resolve_dataset(&state, &id).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let saved = settings_for(&ai_settings, &key, &dataset.name);
    let mut candidate = saved.clone();
    candidate.dataset = key.clone();
    if let Some(excluded) = input.excluded_folders {
        candidate.excluded_folders = excluded;
    }
    if let Some(max_file_bytes) = input.max_file_bytes {
        candidate.max_file_bytes = max_file_bytes;
    }
    if let Some(languages) = input.ocr_languages {
        candidate.ocr_languages = languages;
    }
    candidate = match normalize_dataset_index_settings(candidate) {
        Ok(settings) => settings,
        Err(message) => return err(StatusCode::BAD_REQUEST, message),
    };
    let Some(files) = state.files.as_ref() else {
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "files service is unavailable",
        );
    };
    let value = match files
        .post_json_value(
            "/api/v1/index/dry-scan",
            &json!({
                "dataset": dataset.name,
                "excludedFolders": candidate.excluded_folders,
                "maxFileBytes": candidate.max_file_bytes,
                "ocrLanguages": candidate.ocr_languages,
            }),
        )
        .await
    {
        Ok(value) => value,
        Err(e) => {
            let status = StatusCode::from_u16(e.status).unwrap_or(StatusCode::BAD_GATEWAY);
            let status = if status == StatusCode::UNAUTHORIZED {
                StatusCode::BAD_GATEWAY
            } else {
                status
            };
            return err(status, e.message);
        }
    };
    let report: crate::rag::BrokerDryScan = match serde_json::from_value(value) {
        Ok(report) => report,
        Err(e) => {
            return err(
                StatusCode::BAD_GATEWAY,
                format!("decoding dry-scan response: {e}"),
            )
        }
    };
    let encrypted = dataset_encrypted(&dataset);
    json(
        StatusCode::OK,
        json!({
            "dataset": key,
            "datasetName": dataset.name,
            "encrypted": encrypted,
            "encryptedWarning": if encrypted { Some(ENCRYPTED_WARNING) } else { None },
            "files": report.files,
            "totalBytes": report.total_bytes,
            "extractableFiles": report.extractable_files,
            "nameOnlyFiles": report.name_only_files,
            "tooLargeFiles": report.too_large_files,
            "excludedEntries": report.excluded_entries,
            "estimatedTokens": report.estimated_tokens,
            "readOnly": report.read_only,
            "readOnlyRefused": report.read_only,
        }),
    )
}

/// `POST /api/ai/datasets/{id}/rescan` — queue an immediate rescan.
pub async fn dataset_rescan(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
    Path(id): Path<String>,
) -> Response {
    if let Err(response) = reject_mcp(&user) {
        return response;
    }
    let ai_settings = match load_settings(&state) {
        Ok(settings) => settings,
        Err(response) => return response,
    };
    let (dataset, key) = match resolve_dataset(&state, &id).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let settings = settings_for(&ai_settings, &key, &dataset.name);
    if !settings.enabled {
        return err(
            StatusCode::CONFLICT,
            "indexing is disabled for this dataset",
        );
    }
    state.rag.update(&key, |runtime| {
        runtime.dirty = true;
    });
    state.rag.notify_change(&key);
    json(
        StatusCode::ACCEPTED,
        json!({ "status": "queued", "dataset": key, "datasetName": dataset.name }),
    )
}

/// `DELETE /api/ai/datasets/{id}/index` — delete the index (FR-RAG-06).
pub async fn dataset_delete_index(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
    Path(id): Path<String>,
) -> Response {
    if let Err(response) = reject_mcp(&user) {
        return response;
    }
    let (dataset, key) = match resolve_dataset(&state, &id).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    if let Err(message) = broker_delete_index(&state, &dataset.name).await {
        return err(
            StatusCode::BAD_GATEWAY,
            format!("deleting the index failed: {message}"),
        );
    }
    state.rag.remove(&key);
    let ai_settings = match load_settings(&state) {
        Ok(settings) => settings,
        Err(response) => return response,
    };
    let view = dataset_view(&state, &ai_settings, &dataset).await;
    json(StatusCode::OK, json!({ "deleted": true, "dataset": view }))
}

/// Build a compact connection list for tests/UI consumers.
pub fn connections_json(ai_settings: &crate::node_settings::AiSettings) -> Vec<Value> {
    ai_settings
        .connections
        .iter()
        .map(|connection| connection_view_json(connection, &ai::fallback_net_config()))
        .collect()
}

/// Test helper: status view from a parsed broker status.
pub fn status_json(status: &BrokerStatus) -> Value {
    serde_json::to_value(status).unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{Dataset, Pool, PoolHealth, PoolScan};
    use crate::node_settings::{AiConnection, AiProvider, DatasetIndexSettings};
    use axum::extract::State as AxumState;
    use axum::http::{Request, StatusCode as AxumStatus};
    use axum::routing::post;
    use axum::{Json, Router};
    use std::sync::Mutex;
    use tower::ServiceExt;

    #[derive(Clone, Default)]
    struct MockAgent {
        datasets: Arc<Mutex<Vec<Dataset>>>,
        pools: Arc<Mutex<Vec<Pool>>>,
        health: Arc<Mutex<PoolHealth>>,
    }

    async fn spawn_router(router: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        format!("http://{addr}")
    }

    async fn mock_agent(agent: MockAgent) -> String {
        let router = Router::new()
            .route(
                "/api/v1/datasets",
                axum::routing::get(|AxumState(agent): AxumState<MockAgent>| async move {
                    Json(agent.datasets.lock().unwrap().clone())
                }),
            )
            .route(
                "/api/v1/pools",
                axum::routing::get(|AxumState(agent): AxumState<MockAgent>| async move {
                    Json(agent.pools.lock().unwrap().clone())
                }),
            )
            .route(
                "/api/v1/pools/{name}",
                axum::routing::get(
                    |AxumState(agent): AxumState<MockAgent>,
                     axum::extract::Path(_name): axum::extract::Path<String>| async move {
                        Json(agent.health.lock().unwrap().clone())
                    },
                ),
            )
            .with_state(agent);
        spawn_router(router).await
    }

    #[derive(Clone, Default)]
    struct MockBroker {
        read_only: Arc<Mutex<bool>>,
        captured: Arc<Mutex<Vec<(String, Value)>>>,
        pending: Arc<Mutex<Vec<Value>>>,
        tokens: Arc<Mutex<u64>>,
        sync_calls: Arc<Mutex<u32>>,
        deleted: Arc<Mutex<u32>>,
        signature: Arc<Mutex<Option<String>>>,
        chunk_text: Arc<Mutex<String>>,
        counts: Arc<Mutex<Value>>,
        cap_reached: Arc<Mutex<bool>>,
        dry_scan: Arc<Mutex<Value>>,
        build_calls: Arc<Mutex<Vec<String>>>,
        stale_build: Arc<Mutex<Option<Value>>>,
    }

    fn ok_json(value: Value) -> (axum::http::StatusCode, Json<Value>) {
        (AxumStatus::OK, Json(value))
    }

    async fn mock_broker(broker: MockBroker) -> String {
        let router = Router::new()
            .route(
                "/api/v1/index/status",
                post(
                    |AxumState(broker): AxumState<MockBroker>, Json(req): Json<Value>| async move {
                        let dataset = req["dataset"].as_str().unwrap_or("").to_string();
                        let signature = broker.signature.lock().unwrap().clone();
                        let tokens = *broker.tokens.lock().unwrap();
                        let read_only = *broker.read_only.lock().unwrap();
                        let cap_reached = *broker.cap_reached.lock().unwrap();
                        let counts = broker.counts.lock().unwrap().clone();
                        let exists = signature.is_some();
                        let (started, swapped) = {
                            let calls = broker.build_calls.lock().unwrap();
                            (
                                calls.iter().any(|call| call == "start"),
                                calls.iter().any(|call| call == "swap"),
                            )
                        };
                        let stale_build = broker.stale_build.lock().unwrap().clone();
                        let building = stale_build.or_else(|| {
                            (started && !swapped).then(|| {
                                json!({
                                    "buildId": "b1",
                                    "signature": "new",
                                    "dimension": 3,
                                    "counts": counts,
                                })
                            })
                        });
                        ok_json(json!({
                            "dataset": dataset,
                            "exists": exists,
                            "signature": signature,
                            "dimension": 3,
                            "chunkCap": 25000,
                            "counts": counts,
                            "tokensThisMonth": tokens,
                            "month": "2026-12",
                            "needsRebuild": false,
                            "corruptRecovered": false,
                            "corruptMovedAside": null,
                            "readOnly": read_only,
                            "building": building,
                            "capReached": cap_reached,
                            "keywordAvailable": true,
                            "semanticAvailable": !read_only,
                            "fallback": null,
                            "lastError": null
                        }))
                    },
                ),
            )
            .route(
                "/api/v1/index/dry-scan",
                post(
                    |AxumState(broker): AxumState<MockBroker>, Json(_req): Json<Value>| async move {
                        let report = broker.dry_scan.lock().unwrap().clone();
                        ok_json(report)
                    },
                ),
            )
            .route(
                "/api/v1/index/delete",
                post(
                    |AxumState(broker): AxumState<MockBroker>, Json(_req): Json<Value>| async move {
                        *broker.deleted.lock().unwrap() += 1;
                        broker.signature.lock().unwrap().take();
                        broker.build_calls.lock().unwrap().clear();
                        ok_json(json!({ "deleted": true }))
                    },
                ),
            )
            .route(
                "/api/v1/index/sync",
                post(
                    |AxumState(broker): AxumState<MockBroker>, Json(req): Json<Value>| async move {
                        broker
                            .captured
                            .lock()
                            .unwrap()
                            .push(("/index/sync".into(), req.clone()));
                        let calls = {
                            let mut calls = broker.sync_calls.lock().unwrap();
                            *calls += 1;
                            *calls
                        };
                        if broker.pending.lock().unwrap().is_empty() && calls == 1 {
                            let text = broker.chunk_text.lock().unwrap().clone();
                            broker
                                .pending
                                .lock()
                                .unwrap()
                                .push(json!({ "id": 1, "fileId": 1, "path": "a.txt", "text": text, "tokens": 7 }));
                            if req.get("buildId").is_none() {
                                *broker.signature.lock().unwrap() = Some(
                                    req["settings"]["signature"].as_str().unwrap_or("").to_string(),
                                );
                            }
                        }
                        let pending = broker.pending.lock().unwrap().len() as u64;
                        let chunks = broker.counts.lock().unwrap()["chunks"].as_u64().unwrap_or(0);
                        ok_json(json!({
                            "dataset": req["dataset"],
                            "scanned": 1,
                            "changed": 1,
                            "extracted": 1,
                            "failed": 0,
                            "removed": 0,
                            "pendingChunks": pending,
                            "chunks": chunks.max(1),
                            "more": false,
                            "capReached": *broker.cap_reached.lock().unwrap(),
                            "needsRebuild": false
                        }))
                    },
                ),
            )
            .route(
                "/api/v1/index/pending",
                post(
                    |AxumState(broker): AxumState<MockBroker>, Json(req): Json<Value>| async move {
                        let all = broker.pending.lock().unwrap().clone();
                        let limit = req["limit"]
                            .as_u64()
                            .map(|limit| limit as usize)
                            .unwrap_or(usize::MAX);
                        let chunks: Vec<Value> = all.iter().take(limit).cloned().collect();
                        ok_json(json!({
                            "chunks": chunks,
                            "totalPending": all.len(),
                            "capReached": *broker.cap_reached.lock().unwrap()
                        }))
                    },
                ),
            )
            .route(
                "/api/v1/index/vectors",
                post(
                    |AxumState(broker): AxumState<MockBroker>, Json(req): Json<Value>| async move {
                        broker
                            .captured
                            .lock()
                            .unwrap()
                            .push(("/index/vectors".into(), req.clone()));
                        let applied = req["vectors"].as_array().map(|a| a.len()).unwrap_or(0);
                        let ids: Vec<i64> = req["vectors"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|v| v["id"].as_i64())
                            .collect();
                        broker
                            .pending
                            .lock()
                            .unwrap()
                            .retain(|chunk| !ids.contains(&chunk["id"].as_i64().unwrap_or(-1)));
                        let tokens = req["tokens"].as_u64().unwrap_or(0);
                        let mut total = broker.tokens.lock().unwrap();
                        *total += tokens;
                        let tokens = *total;
                        let mut counts = broker.counts.lock().unwrap();
                        counts["chunks"] = json!(applied.max(1));
                        counts["embeddedChunks"] = json!(applied);
                        counts["files"] = json!(1);
                        counts["indexedFiles"] = json!(1);
                        ok_json(json!({
                            "applied": applied,
                            "tokensThisMonth": tokens,
                            "excluded": 0
                        }))
                    },
                ),
            )
            .route(
                "/api/v1/index/build/start",
                post(
                    |AxumState(broker): AxumState<MockBroker>, Json(req): Json<Value>| async move {
                        broker
                            .captured
                            .lock()
                            .unwrap()
                            .push(("/index/build/start".into(), req));
                        broker.build_calls.lock().unwrap().push("start".into());
                        ok_json(json!({ "buildId": "b1" }))
                    },
                ),
            )
            .route(
                "/api/v1/index/build/swap",
                post(
                    |AxumState(broker): AxumState<MockBroker>, Json(req): Json<Value>| async move {
                        broker
                            .captured
                            .lock()
                            .unwrap()
                            .push(("/index/build/swap".into(), req));
                        broker.build_calls.lock().unwrap().push("swap".into());
                        *broker.signature.lock().unwrap() = Some("aic-1:embed:3".into());
                        ok_json(json!({
                            "dataset": "tank/docs",
                            "exists": true,
                            "signature": "aic-1:embed:3",
                            "dimension": 3,
                            "chunkCap": 25000,
                            "counts": { "files": 1, "indexedFiles": 1, "nameOnlyFiles": 0, "failedFiles": 0, "chunks": 1, "embeddedChunks": 1 },
                            "tokensThisMonth": *broker.tokens.lock().unwrap(),
                            "month": "2026-12",
                            "readOnly": false,
                            "capReached": false,
                            "keywordAvailable": true,
                            "semanticAvailable": true
                        }))
                    },
                ),
            )
            .route(
                "/api/v1/index/build/discard",
                post(
                    |AxumState(broker): AxumState<MockBroker>, Json(req): Json<Value>| async move {
                        broker
                            .captured
                            .lock()
                            .unwrap()
                            .push(("/index/build/discard".into(), req));
                        broker.build_calls.lock().unwrap().push("discard".into());
                        ok_json(json!({ "discarded": true }))
                    },
                ),
            )
            .with_state(broker);
        spawn_router(router).await
    }

    #[derive(Clone, Default)]
    struct MockProvider {
        calls: Arc<Mutex<u32>>,
        fail: Arc<Mutex<bool>>,
        auth_headers: Arc<Mutex<Vec<Option<String>>>>,
        dimension: usize,
        on_first_call: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
    }

    async fn mock_provider(provider: MockProvider) -> String {
        let router = Router::new()
            .route(
                "/v1/embeddings",
                post(
                    |AxumState(provider): AxumState<MockProvider>,
                     headers: axum::http::HeaderMap,
                     Json(req): Json<Value>| async move {
                        *provider.calls.lock().unwrap() += 1;
                        if let Some(signal) = provider.on_first_call.lock().unwrap().take() {
                            let _ = signal.send(());
                        }
                        provider.auth_headers.lock().unwrap().push(
                            headers
                                .get(axum::http::header::AUTHORIZATION)
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_string),
                        );
                        if *provider.fail.lock().unwrap() {
                            return (
                                AxumStatus::INTERNAL_SERVER_ERROR,
                                Json(json!({ "error": "provider failure" })),
                            );
                        }
                        let count = req["input"].as_array().map(|a| a.len()).unwrap_or(0);
                        let data: Vec<Value> = (0..count)
                            .map(|i| {
                                json!({
                                    "index": i,
                                    "embedding": vec![0.1f32; provider.dimension]
                                })
                            })
                            .collect();
                        (AxumStatus::OK, Json(json!({ "data": data })))
                    },
                ),
            )
            .with_state(provider);
        spawn_router(router).await
    }

    fn dataset() -> Dataset {
        Dataset {
            name: "tank/docs".into(),
            mountpoint: "/var/mnt/tank/docs".into(),
            encryption: "aes-256-gcm".into(),
            keystatus: "available".into(),
            guid: "g-docs".into(),
            mounted: true,
            ..Default::default()
        }
    }

    fn agent_with(dataset: Dataset, health: PoolHealth) -> MockAgent {
        MockAgent {
            datasets: Arc::new(Mutex::new(vec![dataset])),
            pools: Arc::new(Mutex::new(vec![Pool {
                name: "tank".into(),
                size: "10T".into(),
                alloc: "5T".into(),
                free: "4.83T".into(),
                health: "ONLINE".into(),
                ..Default::default()
            }])),
            health: Arc::new(Mutex::new(health)),
        }
    }

    fn default_broker() -> MockBroker {
        MockBroker {
            dry_scan: Arc::new(Mutex::new(json!({
                "files": 12,
                "totalBytes": 2048,
                "extractableFiles": 8,
                "nameOnlyFiles": 3,
                "tooLargeFiles": 1,
                "excludedEntries": 2,
                "estimatedTokens": 512,
                "readOnly": false
            }))),
            chunk_text: Arc::new(Mutex::new("hello indexed world".into())),
            counts: Arc::new(Mutex::new(json!({
                "files": 0, "indexedFiles": 0, "nameOnlyFiles": 0,
                "failedFiles": 0, "chunks": 0, "embeddedChunks": 0
            }))),
            ..Default::default()
        }
    }

    fn admin_request(method: &str, uri: &str, body: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .extension(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                55555u16,
            ))))
            .header(crate::auth::PROXY_SECRET_HEADER, "test-secret")
            .header("Remote-User", "admin")
            .header("Remote-Groups", "naslos_admins");
        if body.is_some() {
            builder = builder.header("content-type", "application/json");
        }
        match body {
            Some(text) => builder.body(Body::from(text.to_string())),
            None => builder.body(Body::empty()),
        }
        .unwrap()
    }

    async fn body_json(response: Response) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), 4 << 20)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    }

    async fn state_with(
        agent: MockAgent,
        broker: MockBroker,
        provider: Option<MockProvider>,
    ) -> (Arc<AppState>, String, String) {
        let agent_url = mock_agent(agent).await;
        let broker_url = mock_broker(broker).await;
        let provider_url = match provider {
            Some(provider) => mock_provider(provider).await,
            None => "http://127.0.0.1:9".to_string(),
        };
        let mut state = AppState::for_test("test-secret");
        state.agent = Some(Arc::new(
            crate::agent::Client::new(&agent_url, "agent-token", "").unwrap(),
        ));
        state.files = Some(Arc::new(
            crate::files::Client::new(&broker_url, "files-token", "").unwrap(),
        ));
        state.ai_net.allow_loopback_for_tests = true;
        (Arc::new(state), broker_url, provider_url)
    }

    fn cloud_connection(id: &str, provider: AiProvider) -> AiConnection {
        AiConnection {
            id: id.into(),
            name: format!("{id} connection"),
            provider,
            base_url: match provider {
                AiProvider::Openai => "https://api.openai.com/v1".into(),
                AiProvider::Mistral => "https://api.mistral.ai/v1".into(),
                _ => "https://example.com/v1".into(),
            },
            embedding_model: "text-embedding-3-small".into(),
            embedding_dimension: Some(3),
            answer_model: "answer-model".into(),
            private_network: false,
            enabled: true,
            has_api_key: true,
        }
    }

    fn local_connection(id: &str, base_url: &str) -> AiConnection {
        AiConnection {
            id: id.into(),
            name: "Local embedding".into(),
            provider: AiProvider::Custom,
            base_url: base_url.to_string(),
            embedding_model: "embed".into(),
            embedding_dimension: Some(3),
            answer_model: "answer".into(),
            private_network: true,
            enabled: true,
            has_api_key: false,
        }
    }

    fn update_body(enabled: bool, connection: &str, accept_consent: bool) -> String {
        json!({
            "enabled": enabled,
            "embeddingConnectionId": connection,
            "embeddingModel": "text-embedding-3-small",
            "answerConnectionId": "",
            "answerModel": "",
            "ocrLanguages": ["eng"],
            "excludedFolders": ["Private"],
            "maxFileBytes": 10485760,
            "monthlyTokenCap": null,
            "acceptCloudConsent": accept_consent,
            "deleteIndex": false
        })
        .to_string()
    }

    #[tokio::test]
    async fn admin_settings_dry_scan_consent_read_only_disabled_and_delete_flow() {
        let agent = agent_with(dataset(), PoolHealth::default());
        let broker = default_broker();
        let (state, _broker_url, _provider_url) = state_with(agent, broker, None).await;
        let ai = crate::node_settings::AiSettings {
            connections: vec![
                cloud_connection("aic-openai", AiProvider::Openai),
                cloud_connection("aic-mistral", AiProvider::Mistral),
            ],
            datasets: Vec::new(),
        };
        state.node_settings.update_ai(ai).unwrap();
        let app = crate::server::build_router(state.clone());

        // Non-admin is refused (admin-only route).
        let mut baseline = admin_request("GET", "/api/ai/datasets", None);
        *baseline.headers_mut() = axum::http::HeaderMap::new();
        baseline.headers_mut().insert(
            crate::auth::PROXY_SECRET_HEADER,
            "test-secret".parse().unwrap(),
        );
        baseline
            .headers_mut()
            .insert("Remote-User", "user".parse().unwrap());
        baseline
            .headers_mut()
            .insert("Remote-Groups", "naslos_users".parse().unwrap());
        let resp = app.clone().oneshot(baseline).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // List shows the dataset with the cloud scope and no keys.
        let resp = app
            .clone()
            .oneshot(admin_request("GET", "/api/ai/datasets", None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["datasets"][0]["dataset"], "g-docs");
        assert_eq!(body["datasets"][0]["encrypted"], true);
        assert_eq!(body["datasets"][0]["settings"]["consentRequired"], false);
        assert_eq!(body["datasets"][0]["scope"], Value::Null);
        assert!(!body.to_string().contains("sk-"));
        assert_eq!(body["ocrLanguages"].as_array().unwrap().len(), 9);
        assert_eq!(body["ocrLanguages"][0]["code"], "eng");

        // Dry scan: counts/size/estimated tokens, no price, encrypted warning.
        let resp = app
            .clone()
            .oneshot(admin_request(
                "POST",
                "/api/ai/datasets/g-docs/dry-scan",
                Some("{}"),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let report = body_json(resp).await;
        assert_eq!(report["files"], 12);
        assert_eq!(report["totalBytes"], 2048);
        assert_eq!(report["estimatedTokens"], 512);
        assert_eq!(report["encrypted"], true);
        assert!(report["encryptedWarning"]
            .as_str()
            .unwrap()
            .contains("leave the encrypted boundary"));
        let report_text = report.to_string().to_lowercase();
        assert!(!report_text.contains("price"));
        assert!(!report_text.contains("cost"));
        assert!(!report_text.contains("usd"));

        // Enabling a cloud provider without consent is refused and asks again.
        let resp = app
            .clone()
            .oneshot(admin_request(
                "PUT",
                "/api/ai/datasets/g-docs",
                Some(&update_body(true, "aic-openai", false)),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let refusal = body_json(resp).await;
        assert_eq!(refusal["consentRequired"], true);
        assert_eq!(refusal["provider"], "openai");
        assert_eq!(refusal["datasetId"], Value::Null);
        assert_eq!(refusal["dataset"], "tank/docs");
        assert!(refusal["error"].as_str().unwrap().contains("OpenAI"));

        // Accepting consent saves and records an audit record naming provider+dataset.
        let resp = app
            .clone()
            .oneshot(admin_request(
                "PUT",
                "/api/ai/datasets/g-docs",
                Some(&update_body(true, "aic-openai", true)),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let saved = state.node_settings.ai().datasets[0].clone();
        assert!(saved.enabled);
        assert_eq!(
            state
                .node_settings
                .ai()
                .connections
                .iter()
                .find(|c| c.id == "aic-openai")
                .map(crate::rag::connection_scope),
            Some("cloud".to_string())
        );
        assert_eq!(
            saved.cloud_consent.as_ref().unwrap().provider,
            AiProvider::Openai
        );
        assert_eq!(saved.excluded_folders, vec!["Private"]);
        assert_eq!(saved.ocr_languages, vec!["eng"]);
        let records = state
            .audit
            .query(&crate::audit::AuditQuery::default())
            .unwrap()
            .records;
        let audit_text = serde_json::to_string(&records).unwrap();
        assert!(audit_text.contains("ai.index.consent"));
        assert!(audit_text.contains("openai"));
        assert!(audit_text.contains("tank/docs"));
        assert!(!audit_text.contains("apiKey"));

        // deleteIndex is refused while enabling (only the disable flow offers it).
        let bad_delete = json!({
            "enabled": true,
            "embeddingConnectionId": "aic-openai",
            "embeddingModel": "text-embedding-3-small",
            "answerConnectionId": "",
            "answerModel": "",
            "ocrLanguages": ["eng"],
            "excludedFolders": [],
            "maxFileBytes": 10485760,
            "monthlyTokenCap": null,
            "acceptCloudConsent": true,
            "deleteIndex": true
        })
        .to_string();
        let resp = app
            .clone()
            .oneshot(admin_request(
                "PUT",
                "/api/ai/datasets/g-docs",
                Some(&bad_delete),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // Changing to a different cloud provider asks again.
        let resp = app
            .clone()
            .oneshot(admin_request(
                "PUT",
                "/api/ai/datasets/g-docs",
                Some(&update_body(true, "aic-mistral", false)),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert_eq!(body_json(resp).await["provider"], "mistral");

        // Disabling with deleteIndex removes the broker index and settings stay.
        let body = json!({
            "enabled": false,
            "embeddingConnectionId": "aic-mistral",
            "embeddingModel": "text-embedding-3-small",
            "answerConnectionId": "",
            "answerModel": "",
            "ocrLanguages": ["eng"],
            "excludedFolders": [],
            "maxFileBytes": 10485760,
            "monthlyTokenCap": null,
            "acceptCloudConsent": false,
            "deleteIndex": true
        })
        .to_string();
        let resp = app
            .clone()
            .oneshot(admin_request("PUT", "/api/ai/datasets/g-docs", Some(&body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let view = body_json(resp).await;
        assert_eq!(view["enabled"], false);
        assert_eq!(view["settings"]["cloudConsent"], Value::Null);

        // Read-only dataset is refused before enabling.
        let read_only_broker = default_broker();
        *read_only_broker.read_only.lock().unwrap() = true;
        let agent = agent_with(dataset(), PoolHealth::default());
        let (ro_state, _broker, _provider) = state_with(agent, read_only_broker, None).await;
        ro_state
            .node_settings
            .update_ai(crate::node_settings::AiSettings {
                connections: vec![cloud_connection("aic-openai", AiProvider::Openai)],
                datasets: Vec::new(),
            })
            .unwrap();
        let ro_app = crate::server::build_router(ro_state);
        let resp = ro_app
            .oneshot(admin_request(
                "PUT",
                "/api/ai/datasets/g-docs",
                Some(&update_body(true, "aic-openai", true)),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert!(body_json(resp).await["error"]
            .as_str()
            .unwrap()
            .contains("read-only"));
    }

    async fn key_kube(dir: &tempfile::TempDir) -> crate::kube::Client {
        let script = dir.path().join("kubectl");
        std::fs::write(
            &script,
            r#"#!/bin/sh
case "$1" in
  get)
    echo '{"apiVersion":"v1","kind":"Secret","data":{"apiKey":"c2stc2VjcmV0"}}'
    ;;
  *)
    echo '{}'
    ;;
esac
"#,
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        crate::kube::Client::with_binary(script.to_str().unwrap(), "naslos-apps")
    }

    async fn pipeline_state(
        broker: MockBroker,
        provider: MockProvider,
        connection: AiConnection,
        settings: DatasetIndexSettings,
    ) -> (Arc<AppState>, tempfile::TempDir) {
        let agent = agent_with(dataset(), PoolHealth::default());
        let (state, _broker_url, provider_url) =
            state_with(agent, broker.clone(), Some(provider.clone())).await;
        let dir = tempfile::tempdir().unwrap();
        let kube = key_kube(&dir).await;
        let mut state = Arc::try_unwrap(state).ok().unwrap();
        state.kube = Some(Arc::new(kube));
        let mut connection = connection;
        connection.base_url = format!("{provider_url}/v1");
        connection.embedding_model = "embed".into();
        connection.embedding_dimension = Some(provider.dimension as u32);
        connection.enabled = true;
        connection.private_network = true;
        state
            .node_settings
            .update_ai(crate::node_settings::AiSettings {
                connections: vec![connection.clone()],
                datasets: Vec::new(),
            })
            .unwrap();
        let mut settings = settings;
        settings.dataset = "g-docs".into();
        settings.enabled = true;
        settings.embedding_connection_id = connection.id.clone();
        settings.embedding_model = "embed".into();
        state.node_settings.update_ai_dataset(settings).unwrap();
        (Arc::new(state), dir)
    }

    #[tokio::test]
    async fn pipeline_embeds_with_api_key_never_sent_to_broker_and_resumes_after_failure() {
        let broker = default_broker();
        let provider = MockProvider {
            dimension: 3,
            ..Default::default()
        };
        let connection = AiConnection {
            has_api_key: true,
            ..local_connection("aic-1", "http://127.0.0.1:9/v1")
        };
        let settings = DatasetIndexSettings {
            enabled: true,
            ..Default::default()
        };
        let (state, _dir) =
            pipeline_state(broker.clone(), provider.clone(), connection, settings).await;
        state.rag.set_backoff_base_secs(1);

        // Provider failure pauses with reason/backoff/alert once.
        *provider.fail.lock().unwrap() = true;
        let outcome = crate::rag::run_dataset(&state, "g-docs").await;
        assert_eq!(outcome.phase, "paused");
        assert!(
            outcome
                .reason
                .as_deref()
                .unwrap_or("")
                .contains("provider error"),
            "{outcome:?}"
        );
        let runtime = state.rag.get("g-docs");
        assert!(runtime.backoff_until.is_some());
        assert!(runtime.alert_sent);
        assert_eq!(runtime.consecutive_failures, 1);
        // Keyword fallback remains available on the existing index.
        let status = crate::rag::broker_status(&state, "tank/docs")
            .await
            .unwrap();
        assert!(status.keyword_available);

        // During backoff the job is paused without calling the provider again.
        let calls_before = *provider.calls.lock().unwrap();
        let outcome = crate::rag::run_dataset(&state, "g-docs").await;
        assert_eq!(outcome.phase, "paused");
        assert!(
            outcome.reason.as_deref().unwrap_or("").contains("backoff"),
            "{outcome:?}"
        );
        assert_eq!(*provider.calls.lock().unwrap(), calls_before);

        // Simulate the backoff window passing; the job resumes and succeeds.
        state.rag.update("g-docs", |runtime| {
            runtime.backoff_until = Some(chrono::Utc::now() - chrono::Duration::seconds(1));
        });
        *provider.fail.lock().unwrap() = false;
        let outcome = crate::rag::run_dataset(&state, "g-docs").await;
        assert_eq!(outcome.phase, "idle", "{outcome:?}");
        assert_eq!(outcome.embedded, 1);
        let runtime = state.rag.get("g-docs");
        assert_eq!(runtime.consecutive_failures, 0);
        assert!(!runtime.alert_sent);
        assert!(runtime.backoff_until.is_none());
        // API key was sent to the provider, never to the root broker.
        let auth = provider.auth_headers.lock().unwrap().clone();
        assert!(auth
            .iter()
            .any(|value| value.as_deref() == Some("Bearer sk-secret")));
        let captured = broker.captured.lock().unwrap().clone();
        for (path, body) in &captured {
            let text = body.to_string();
            assert!(
                !text.contains("sk-secret"),
                "key leaked to broker at {path}"
            );
            assert!(
                !text.contains("hello indexed world"),
                "chunk text must stay out of vector request at {path}"
            );
        }
        assert!(captured.iter().any(|(path, _)| path == "/index/vectors"));
    }

    #[tokio::test]
    async fn in_flight_indexing_aborts_before_the_next_batch_when_the_connection_changes() {
        let broker = default_broker();
        for id in 1..=17 {
            broker.pending.lock().unwrap().push(json!({
                "id": id,
                "fileId": 1,
                "path": format!("file-{id}.txt"),
                "text": format!("chunk {id}"),
                "tokens": 1
            }));
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        let provider = MockProvider {
            dimension: 3,
            on_first_call: Arc::new(Mutex::new(Some(tx))),
            ..Default::default()
        };
        let connection = local_connection("aic-1", "http://127.0.0.1:9/v1");
        let settings = DatasetIndexSettings {
            enabled: true,
            ..Default::default()
        };
        let (state, _dir) =
            pipeline_state(broker.clone(), provider.clone(), connection, settings).await;
        let runner = {
            let state = state.clone();
            tokio::spawn(async move { crate::rag::run_dataset(&state, "g-docs").await })
        };
        rx.await.unwrap();
        // Change the embedding endpoint while the first batch is in flight.
        let mut ai = state.node_settings.ai();
        ai.connections[0].base_url = "http://127.0.0.1:9/v2".into();
        state.node_settings.update_ai(ai).unwrap();
        let outcome = runner.await.unwrap();
        assert_eq!(*provider.calls.lock().unwrap(), 1, "{outcome:?}");
        assert_eq!(outcome.phase, "paused", "{outcome:?}");
        assert!(
            outcome
                .reason
                .as_deref()
                .unwrap_or("")
                .contains("endpoint changed"),
            "{outcome:?}"
        );
        // No vector request for the remaining chunk reached the broker.
        let vectors_posts = broker
            .captured
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _)| path == "/index/vectors")
            .count();
        assert_eq!(vectors_posts, 1);
        assert_eq!(broker.pending.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn token_cap_stops_embeddings_and_cap_chunk_status_pauses() {
        let broker = default_broker();
        *broker.tokens.lock().unwrap() = 100;
        let provider = MockProvider {
            dimension: 3,
            ..Default::default()
        };
        let connection = local_connection("aic-1", "http://127.0.0.1:9/v1");
        let settings = DatasetIndexSettings {
            enabled: true,
            monthly_token_cap: Some(100),
            ..Default::default()
        };
        let (state, _dir) =
            pipeline_state(broker.clone(), provider.clone(), connection, settings).await;
        let outcome = crate::rag::run_dataset(&state, "g-docs").await;
        assert_eq!(outcome.phase, "paused");
        assert!(
            outcome
                .reason
                .as_deref()
                .unwrap_or("")
                .contains("token cap"),
            "{outcome:?}"
        );
        assert_eq!(*provider.calls.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn model_change_builds_alongside_and_swaps() {
        let broker = default_broker();
        *broker.signature.lock().unwrap() = Some("old:model:3".into());
        *broker.counts.lock().unwrap() = json!({
            "files": 1, "indexedFiles": 1, "nameOnlyFiles": 0,
            "failedFiles": 0, "chunks": 1, "embeddedChunks": 1
        });
        let provider = MockProvider {
            dimension: 3,
            ..Default::default()
        };
        let connection = local_connection("aic-1", "http://127.0.0.1:9/v1");
        let settings = DatasetIndexSettings {
            enabled: true,
            ..Default::default()
        };
        let (state, _dir) =
            pipeline_state(broker.clone(), provider.clone(), connection, settings).await;
        let outcome = crate::rag::run_dataset(&state, "g-docs").await;
        assert_eq!(outcome.phase, "idle", "{outcome:?}");
        let calls = broker.build_calls.lock().unwrap().clone();
        assert_eq!(calls, vec!["start".to_string(), "swap".to_string()]);
        let captured = broker.captured.lock().unwrap().clone();
        assert!(captured
            .iter()
            .any(|(path, body)| path == "/index/sync" && body["buildId"] == "b1"));
        assert!(captured
            .iter()
            .any(|(path, body)| path == "/index/vectors" && body["buildId"] == "b1"));
        assert!(captured.iter().any(|(path, _)| path == "/index/build/swap"));
        assert_eq!(state.rag.get("g-docs").building, None);
    }

    #[tokio::test]
    async fn stale_build_is_discarded_when_signature_changed_and_orphan_is_discarded_on_revert() {
        let broker = default_broker();
        *broker.signature.lock().unwrap() = Some("old:model:3".into());
        *broker.counts.lock().unwrap() = json!({
            "files": 1, "indexedFiles": 1, "nameOnlyFiles": 0,
            "failedFiles": 0, "chunks": 1, "embeddedChunks": 1
        });
        *broker.stale_build.lock().unwrap() = Some(json!({
            "buildId": "b1",
            "signature": "stale:model:3",
            "dimension": 3,
            "counts": { "files": 1, "indexedFiles": 1, "nameOnlyFiles": 0, "failedFiles": 0, "chunks": 1, "embeddedChunks": 0 }
        }));
        let provider = MockProvider {
            dimension: 3,
            ..Default::default()
        };
        let connection = local_connection("aic-1", "http://127.0.0.1:9/v1");
        let settings = DatasetIndexSettings {
            enabled: true,
            ..Default::default()
        };
        let (state, _dir) =
            pipeline_state(broker.clone(), provider.clone(), connection, settings).await;
        state.rag.update("g-docs", |runtime| {
            runtime.building = Some("b1".into());
        });
        let outcome = crate::rag::run_dataset(&state, "g-docs").await;
        assert_eq!(outcome.phase, "idle", "{outcome:?}");
        let captured = broker.captured.lock().unwrap().clone();
        assert!(
            captured
                .iter()
                .any(|(path, body)| path == "/index/build/discard" && body["buildId"] == "b1"),
            "stale build with the same id but a different signature must be discarded: {captured:?}"
        );
        assert!(captured.iter().any(
            |(path, body)| path == "/index/build/start" && body["signature"] == "aic-1:embed:3"
        ));

        // Reverting to the current model while a build flag is set discards
        // the orphaned build instead of leaving it in the broker.
        let broker = default_broker();
        let provider = MockProvider {
            dimension: 3,
            ..Default::default()
        };
        let connection = local_connection("aic-1", "http://127.0.0.1:9/v1");
        let settings = DatasetIndexSettings {
            enabled: true,
            ..Default::default()
        };
        let (state, _dir) =
            pipeline_state(broker.clone(), provider.clone(), connection, settings).await;
        state.rag.update("g-docs", |runtime| {
            runtime.building = Some("orphan-build".into());
        });
        let outcome = crate::rag::run_dataset(&state, "g-docs").await;
        assert_eq!(outcome.phase, "idle", "{outcome:?}");
        let captured = broker.captured.lock().unwrap().clone();
        assert!(
            captured.iter().any(|(path, body)| {
                path == "/index/build/discard" && body["buildId"] == "orphan-build"
            }),
            "orphaned build must be discarded: {captured:?}"
        );
        assert_eq!(state.rag.get("g-docs").building, None);
    }

    #[tokio::test]
    async fn load_control_pauses_during_scrub_without_embedding() {
        let broker = default_broker();
        let provider = MockProvider {
            dimension: 3,
            ..Default::default()
        };
        let connection = local_connection("aic-1", "http://127.0.0.1:9/v1");
        let settings = DatasetIndexSettings {
            enabled: true,
            ..Default::default()
        };
        let agent = agent_with(
            dataset(),
            PoolHealth {
                name: "tank".into(),
                state: "ONLINE".into(),
                scan_status: Some(PoolScan {
                    function: "scrub".into(),
                    state: "in progress".into(),
                    in_progress: true,
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        let broker_url = mock_broker(broker.clone()).await;
        let provider_url = mock_provider(provider.clone()).await;
        let agent_url = mock_agent(agent).await;
        let mut state = AppState::for_test("test-secret");
        state.agent = Some(Arc::new(
            crate::agent::Client::new(&agent_url, "t", "").unwrap(),
        ));
        state.files = Some(Arc::new(
            crate::files::Client::new(&broker_url, "t", "").unwrap(),
        ));
        state.ai_net.allow_loopback_for_tests = true;
        let dir = tempfile::tempdir().unwrap();
        state.kube = Some(Arc::new(key_kube(&dir).await));
        let mut connection = connection;
        connection.base_url = format!("{provider_url}/v1");
        state
            .node_settings
            .update_ai(crate::node_settings::AiSettings {
                connections: vec![connection.clone()],
                datasets: Vec::new(),
            })
            .unwrap();
        let mut settings = settings;
        settings.dataset = "g-docs".into();
        settings.embedding_connection_id = connection.id;
        settings.embedding_model = "embed".into();
        state.node_settings.update_ai_dataset(settings).unwrap();
        let state = Arc::new(state);
        let outcome = crate::rag::run_dataset(&state, "g-docs").await;
        assert_eq!(outcome.phase, "paused");
        assert!(
            outcome.reason.as_deref().unwrap_or("").contains("scrub"),
            "{outcome:?}"
        );
        assert_eq!(*provider.calls.lock().unwrap(), 0);
        assert!(broker.captured.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn mcp_tokens_are_refused_on_indexing_routes() {
        let agent = agent_with(dataset(), PoolHealth::default());
        let broker = default_broker();
        let (state, _broker, _provider) = state_with(agent, broker, None).await;
        let app = crate::server::internal_router(state);
        let mut request = admin_request("GET", "/api/ai/datasets", None);
        *request.uri_mut() = "/api/ai/datasets".parse().unwrap();
        // internal_router uses the synthetic mcp identity for requests without
        // an identity extension; mimic the C1 MCP refusal test.
        request.extensions_mut().insert(Arc::new(UserInfo {
            username: "mcp:token".into(),
            groups: vec!["naslos_admins".into()],
            email: String::new(),
            display_name: String::new(),
        }));
        let resp = app.oneshot(request).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    fn dataset_update_body(
        embedding_id: &str,
        embedding_model: &str,
        answer_id: &str,
        accept_consent: bool,
    ) -> String {
        json!({
            "enabled": true,
            "embeddingConnectionId": embedding_id,
            "embeddingModel": embedding_model,
            "answerConnectionId": answer_id,
            "answerModel": if answer_id.is_empty() { "" } else { "answer-model" },
            "ocrLanguages": ["eng"],
            "excludedFolders": [],
            "maxFileBytes": 52428800,
            "monthlyTokenCap": null,
            "acceptCloudConsent": accept_consent,
            "deleteIndex": false
        })
        .to_string()
    }

    #[tokio::test]
    async fn answer_provider_consent_is_recorded_independently_of_embedding_consent() {
        let agent = agent_with(dataset(), PoolHealth::default());
        let broker = default_broker();
        let (state, _broker_url, _provider_url) = state_with(agent, broker, None).await;
        let ai = crate::node_settings::AiSettings {
            connections: vec![
                local_connection("aic-local", "http://127.0.0.1:9/v1"),
                cloud_connection("aic-openai", AiProvider::Openai),
                cloud_connection("aic-mistral", AiProvider::Mistral),
            ],
            datasets: Vec::new(),
        };
        state.node_settings.update_ai(ai).unwrap();
        let app = crate::server::build_router(state.clone());

        // Local embedding + cloud answer: the answer provider needs its own
        // consent even though no embedding consent exists.
        let body = dataset_update_body("aic-local", "embed", "aic-openai", false);
        let resp = app
            .clone()
            .oneshot(admin_request("PUT", "/api/ai/datasets/g-docs", Some(&body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let refusal = body_json(resp).await;
        assert_eq!(refusal["consentRequired"], true);
        assert_eq!(refusal["answerConsentRequired"], true);
        assert_eq!(refusal["answerProvider"], "openai");
        assert_eq!(state.node_settings.ai().datasets.len(), 0);

        let body = dataset_update_body("aic-local", "embed", "aic-openai", true);
        let resp = app
            .clone()
            .oneshot(admin_request("PUT", "/api/ai/datasets/g-docs", Some(&body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let view = body_json(resp).await;
        assert_eq!(view["settings"]["cloudConsent"], Value::Null);
        assert_eq!(view["settings"]["answerCloudConsent"]["provider"], "openai");
        assert_eq!(view["settings"]["answerConsentRequired"], false);
        let records = state
            .audit
            .query(&crate::audit::AuditQuery::default())
            .unwrap()
            .records;
        let consent_records: Vec<&Value> = records
            .iter()
            .filter(|record| record["action"]["name"] == "ai.index.consent")
            .collect();
        assert!(consent_records.iter().any(|record| {
            record["action"]["params"]["purpose"] == "answer"
                && record["action"]["params"]["provider"] == "openai"
        }));
        assert!(!serde_json::to_string(&records).unwrap().contains("apiKey"));

        // Changing the answer provider asks again and replaces the answer
        // consent, leaving the (absent) embedding consent unchanged.
        let body = dataset_update_body("aic-local", "embed", "aic-mistral", false);
        let resp = app
            .clone()
            .oneshot(admin_request("PUT", "/api/ai/datasets/g-docs", Some(&body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert_eq!(body_json(resp).await["answerProvider"], "mistral");
        let body = dataset_update_body("aic-local", "embed", "aic-mistral", true);
        let resp = app
            .clone()
            .oneshot(admin_request("PUT", "/api/ai/datasets/g-docs", Some(&body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let view = body_json(resp).await;
        assert_eq!(
            view["settings"]["answerCloudConsent"]["provider"],
            "mistral"
        );

        // Cloud embedding A + cloud answer B stores two independent consents.
        let body =
            dataset_update_body("aic-openai", "text-embedding-3-small", "aic-mistral", false);
        let resp = app
            .clone()
            .oneshot(admin_request("PUT", "/api/ai/datasets/g-docs", Some(&body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert_eq!(body_json(resp).await["provider"], "openai");
        let body = dataset_update_body("aic-openai", "text-embedding-3-small", "aic-mistral", true);
        let resp = app
            .clone()
            .oneshot(admin_request("PUT", "/api/ai/datasets/g-docs", Some(&body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let view = body_json(resp).await;
        assert_eq!(view["settings"]["cloudConsent"]["provider"], "openai");
        assert_eq!(
            view["settings"]["answerCloudConsent"]["provider"],
            "mistral"
        );
    }
}
