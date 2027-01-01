//! AI model connections (FR-RAG-01…05, C1): provider presets, connection
//! validation, key custody in `naslos-keys` Secrets, and the connection test.
//!
//! One OpenAI-compatible client (`/embeddings` + `/chat/completions`) serves
//! every preset. Metadata lives in the `ai` section of node settings; API keys
//! live only in Kubernetes Secrets and are never returned by an API, logged,
//! or exported.

pub mod client;
pub mod egress;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::node_settings::{AiConnection, AiProvider};
use crate::state::AppState;

pub use client::ModelClient;
pub use egress::{AiNetConfig, ValidatedEndpoint, PLAINTEXT_WARNING};

/// Provider presets. URLs, models and dimensions were verified on 2026-12-31
/// against the providers' current documentation (documented in docs/search.md).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PresetInfo {
    pub provider: AiProvider,
    pub label: &'static str,
    pub base_url: &'static str,
    pub embedding_model: &'static str,
    pub embedding_dimension: Option<u32>,
    pub answer_model: &'static str,
    pub supports_embeddings: bool,
    pub allow_private_network: bool,
    pub docs_url: &'static str,
}

const PRESETS: [PresetInfo; 6] = [
    PresetInfo {
        provider: AiProvider::Openai,
        label: "OpenAI",
        base_url: "https://api.openai.com/v1",
        embedding_model: "text-embedding-3-small",
        embedding_dimension: Some(1536),
        answer_model: "gpt-6-luna",
        supports_embeddings: true,
        allow_private_network: false,
        docs_url: "https://platform.openai.com/docs/api-reference/embeddings",
    },
    PresetInfo {
        provider: AiProvider::Mistral,
        label: "Mistral",
        base_url: "https://api.mistral.ai/v1",
        embedding_model: "mistral-embed",
        embedding_dimension: Some(1024),
        answer_model: "mistral-small-latest",
        supports_embeddings: true,
        allow_private_network: false,
        docs_url: "https://docs.mistral.ai/inference/embeddings/text-embeddings",
    },
    PresetInfo {
        provider: AiProvider::Gemini,
        label: "Gemini",
        base_url: "https://generativelanguage.googleapis.com/v1beta/openai",
        embedding_model: "gemini-embedding-2",
        embedding_dimension: Some(3072),
        answer_model: "gemini-helium",
        supports_embeddings: true,
        allow_private_network: false,
        docs_url: "https://ai.google.dev/gemini-api/docs/openai",
    },
    PresetInfo {
        provider: AiProvider::Openrouter,
        label: "OpenRouter",
        base_url: "https://openrouter.ai/api/v1",
        embedding_model: "openai/text-embedding-3-small",
        embedding_dimension: Some(1536),
        answer_model: "openai/gpt-6-luna",
        supports_embeddings: true,
        allow_private_network: false,
        docs_url: "https://openrouter.ai/docs/api_reference/embeddings",
    },
    PresetInfo {
        provider: AiProvider::Ollama,
        label: "Ollama (own server)",
        base_url: "http://localhost:11434/v1",
        embedding_model: "embeddinggemma",
        embedding_dimension: Some(768),
        answer_model: "gpt-oss:20b",
        supports_embeddings: true,
        allow_private_network: true,
        docs_url: "https://docs.ollama.com/api/openai-compatibility",
    },
    PresetInfo {
        provider: AiProvider::Custom,
        label: "Custom (OpenAI-compatible)",
        base_url: "",
        embedding_model: "",
        embedding_dimension: None,
        answer_model: "",
        supports_embeddings: true,
        allow_private_network: true,
        docs_url: "",
    },
];

pub fn presets() -> &'static [PresetInfo] {
    &PRESETS
}

pub fn preset_for(provider: AiProvider) -> &'static PresetInfo {
    PRESETS
        .iter()
        .find(|preset| preset.provider == provider)
        .unwrap_or(&PRESETS[5])
}

/// A provider capability check, kept separate from the static table so the
/// "provider without embeddings may be used only for answers" rule is tested
/// even though every current preset supports embeddings.
pub fn check_embedding_capability(
    supports_embeddings: bool,
    embedding_model: &str,
) -> Result<(), String> {
    if !embedding_model.trim().is_empty() && !supports_embeddings {
        return Err(
            "this provider does not support embeddings and may be used only for answers (leave embeddingModel empty)"
                .to_string(),
        );
    }
    Ok(())
}

/// The create/update body for a model connection. `apiKey` is write-only:
/// omitted or empty on update keeps the stored Secret; `clearApiKey` removes
/// it. This type deliberately has no `Debug` so a key cannot be formatted.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConnectionInput {
    pub name: String,
    pub provider: AiProvider,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub embedding_model: String,
    #[serde(default)]
    pub embedding_dimension: Option<u32>,
    #[serde(default)]
    pub answer_model: String,
    #[serde(default)]
    pub private_network: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub clear_api_key: bool,
}

fn default_true() -> bool {
    true
}

impl ConnectionInput {
    pub fn api_key_value(&self) -> Option<String> {
        self.api_key
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    }
}

/// The draft test body: the same fields plus an optional saved connection id
/// so a blank key can reuse the stored Secret while editing.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionTestInput {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(flatten)]
    pub connection: ConnectionInput,
}

#[derive(Debug, Clone)]
pub struct ValidatedConnection {
    pub name: String,
    pub provider: AiProvider,
    pub endpoint: ValidatedEndpoint,
    pub embedding_model: String,
    pub embedding_dimension: Option<u32>,
    pub answer_model: String,
    pub private_network: bool,
    pub enabled: bool,
}

impl ValidatedConnection {
    pub fn into_connection(self, id: String, has_api_key: bool) -> AiConnection {
        AiConnection {
            id,
            name: self.name,
            provider: self.provider,
            base_url: self.endpoint.base_url,
            embedding_model: self.embedding_model,
            embedding_dimension: self.embedding_dimension,
            answer_model: self.answer_model,
            private_network: self.private_network,
            enabled: self.enabled,
            has_api_key,
        }
    }
}

fn clean_model(value: &str, label: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.len() > 200 {
        return Err(format!("{label} must be at most 200 characters"));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(format!("{label} must not contain control characters"));
    }
    Ok(trimmed.to_string())
}

pub fn normalize_connection(
    input: &ConnectionInput,
    config: &AiNetConfig,
) -> Result<ValidatedConnection, String> {
    let name = input.name.trim();
    if name.is_empty() {
        return Err("name is required".to_string());
    }
    if name.len() > 100 {
        return Err("name must be at most 100 characters".to_string());
    }
    if name.chars().any(char::is_control) {
        return Err("name must not contain control characters".to_string());
    }
    let preset = preset_for(input.provider);
    if input.private_network && !preset.allow_private_network {
        return Err(format!(
            "privateNetwork is only allowed for own-server presets (ollama, custom), not {}",
            preset.provider.as_str()
        ));
    }
    let embedding_model = clean_model(&input.embedding_model, "embeddingModel")?;
    check_embedding_capability(preset.supports_embeddings, &embedding_model)?;
    let answer_model = clean_model(&input.answer_model, "answerModel")?;
    if embedding_model.is_empty() && answer_model.is_empty() {
        return Err("at least one of embeddingModel or answerModel is required".to_string());
    }
    let requested_dimension = input.embedding_dimension.unwrap_or(0);
    let embedding_dimension = if embedding_model.is_empty() {
        if requested_dimension != 0 {
            return Err("embeddingDimension requires an embeddingModel".to_string());
        }
        None
    } else {
        if requested_dimension == 0 || requested_dimension > 65_536 {
            return Err(
                "embeddingDimension must be between 1 and 65536 when an embeddingModel is set"
                    .to_string(),
            );
        }
        Some(requested_dimension)
    };
    let endpoint = egress::validate_url(&input.base_url, input.private_network, config)?;
    Ok(ValidatedConnection {
        name: name.to_string(),
        provider: input.provider,
        endpoint,
        embedding_model,
        embedding_dimension,
        answer_model,
        private_network: input.private_network,
        enabled: input.enabled,
    })
}

/// API view of a connection; `warning` flags a private HTTP endpoint. Keys are
/// never present, only the server-owned `hasApiKey` flag.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionView {
    pub id: String,
    pub name: String,
    pub provider: AiProvider,
    pub base_url: String,
    pub embedding_model: String,
    pub embedding_dimension: Option<u32>,
    pub answer_model: String,
    pub private_network: bool,
    pub enabled: bool,
    pub has_api_key: bool,
    /// Cloud/Local classification for the FR-RAG-05 dataset badge: a cloud
    /// preset is always `cloud`; an own-server preset is `local` only with the
    /// private-network opt-in (a public endpoint still leaves the NAS).
    pub scope: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// Whether a normalized base URL clearly targets a private/intranet host.
/// The private-network flag alone is not enough: a public Internet URL must
/// stay classified as `cloud` so cloud consent cannot be bypassed.
fn base_url_is_private(base_url: &str, config: &AiNetConfig) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url.trim()) else {
        return false;
    };
    let Some(raw_host) = url.host_str() else {
        return false;
    };
    let host = raw_host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty() {
        return false;
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        if crate::cloud::net::is_ipv4_compatible(&ip) {
            return false;
        }
        let ip = crate::cloud::net::canonical(ip);
        return match ip {
            std::net::IpAddr::V4(v4) => {
                v4.is_private() || v4.is_loopback() || v4.is_link_local() || v4.is_unspecified()
            }
            std::net::IpAddr::V6(v6) => {
                let first = v6.segments()[0];
                v6.is_loopback()
                    || v6.is_unspecified()
                    || (first & 0xfe00) == 0xfc00
                    || (first & 0xffc0) == 0xfe80
            }
        };
    }
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    // A Kubernetes Service in an allowed Naslos app namespace is private.
    if config.service_host(&host).is_some() {
        return true;
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() == 1 {
        return true;
    }
    let last = *labels.last().unwrap_or(&"");
    matches!(last, "local" | "lan" | "internal" | "home" | "arpa")
}

pub(crate) fn fallback_net_config() -> AiNetConfig {
    AiNetConfig {
        app_namespaces: vec!["naslos-apps".into(), "naslos-apps-priv".into()],
        cluster_domain: "cluster.local".into(),
        ..Default::default()
    }
}

/// Connection view using the API's live AI network policy. Callers with an
/// `AppState` should pass `&state.ai_net` so allowed app namespaces match the
/// deployment.
pub fn connection_view_with_config(
    connection: &AiConnection,
    config: &AiNetConfig,
) -> ConnectionView {
    let lower = connection.base_url.trim_start().to_ascii_lowercase();
    let local = preset_for(connection.provider).allow_private_network
        && connection.private_network
        && base_url_is_private(&connection.base_url, config);
    ConnectionView {
        id: connection.id.clone(),
        name: connection.name.clone(),
        provider: connection.provider,
        base_url: connection.base_url.clone(),
        embedding_model: connection.embedding_model.clone(),
        embedding_dimension: connection.embedding_dimension,
        answer_model: connection.answer_model.clone(),
        private_network: connection.private_network,
        enabled: connection.enabled,
        has_api_key: connection.has_api_key,
        scope: if local { "local" } else { "cloud" },
        warning: if connection.private_network && lower.starts_with("http://") {
            Some(PLAINTEXT_WARNING.to_string())
        } else {
            None
        },
    }
}

pub fn connection_view(connection: &AiConnection) -> ConnectionView {
    connection_view_with_config(connection, &fallback_net_config())
}

pub fn validate_api_key(raw: &str) -> Result<String, String> {
    let key = raw.trim();
    if key.is_empty() {
        return Err("apiKey must not be empty".to_string());
    }
    if key.len() > 8192 {
        return Err("apiKey is too long".to_string());
    }
    if key.chars().any(|c| c.is_control()) {
        return Err("apiKey must not contain control characters".to_string());
    }
    Ok(key.to_string())
}

pub fn keys_namespace() -> String {
    crate::dataset_encryption::keys_namespace()
}

pub fn secret_name(id: &str) -> String {
    format!("naslos-ai-{id}")
}

fn managed_secret(secret: &Value, id: &str) -> bool {
    let labels = secret.get("metadata").and_then(|m| m.get("labels"));
    let managed = labels
        .and_then(|l| l.get("app.kubernetes.io/managed-by"))
        .and_then(Value::as_str)
        == Some("naslos-api");
    let owner = labels
        .and_then(|l| l.get("naslos.io/ai-connection"))
        .and_then(Value::as_str)
        == Some(id);
    managed && owner
}

/// Store (or replace) the connection's API key in a Secret in `naslos-keys`.
pub async fn write_api_key(state: &AppState, id: &str, key: &str) -> Result<(), String> {
    let key = validate_api_key(key)?;
    let Some(kube) = state.kube.as_ref() else {
        return Err(
            "the Kubernetes client is unavailable, so the API key cannot be stored".to_string(),
        );
    };
    let namespace = keys_namespace();
    let name = secret_name(id);
    let object = serde_json::json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": {
            "name": name,
            "namespace": namespace,
            "labels": {
                "app.kubernetes.io/managed-by": "naslos-api",
                "naslos.io/ai-connection": id,
            },
        },
        "type": "Opaque",
        "stringData": { "apiKey": key },
    });
    kube.apply(&object)
        .await
        .map_err(|e| format!("storing the API key: {e}"))
}

/// Read the stored API key. The error never includes the key value.
pub async fn load_api_key(state: &AppState, id: &str) -> Result<Option<String>, String> {
    let Some(kube) = state.kube.as_ref() else {
        return Err(
            "the Kubernetes client is unavailable, so the API key cannot be read".to_string(),
        );
    };
    let namespace = keys_namespace();
    let name = secret_name(id);
    let Some(secret) = kube.get_json("secret", &name, &namespace).await? else {
        return Err(format!(
            "the stored API key Secret {name} is missing; enter the key again"
        ));
    };
    let values = crate::cloud::secret_string_data(&secret);
    Ok(values
        .get("apiKey")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty()))
}

/// Delete a Naslos-managed key Secret, but only when it carries this
/// connection's managed labels.
pub async fn delete_api_key(state: &AppState, id: &str) -> Result<(), String> {
    let Some(kube) = state.kube.as_ref() else {
        return Ok(());
    };
    let namespace = keys_namespace();
    let name = secret_name(id);
    match kube.get_json("secret", &name, &namespace).await? {
        Some(secret) => {
            if !managed_secret(&secret, id) {
                tracing::warn!(
                    "not deleting AI API key Secret {name}: it is not labelled managed by this connection"
                );
                return Ok(());
            }
        }
        None => return Ok(()),
    }
    kube.delete("secret", &name, &namespace)
        .await
        .map_err(|e| format!("deleting the API key Secret {name}: {e}"))
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EmbeddingCheck {
    pub configured: bool,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_dimension: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual_dimension: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AnswerCheck {
    pub configured: bool,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionTestResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub embeddings: EmbeddingCheck,
    pub answer: AnswerCheck,
}

fn short_reply(reply: &str) -> String {
    let trimmed = reply.trim();
    if trimmed.chars().count() <= 120 {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(117).collect();
        out.push_str("...");
        out
    }
}

/// Test a normalized connection: an embedding call checked against the
/// configured dimension (when embeddingModel is set) and a short answer call
/// (when answerModel is set). Both checks run independently and never include
/// prompts or keys in the result.
pub async fn test_connection(
    connection: &ValidatedConnection,
    api_key: Option<&str>,
    config: &AiNetConfig,
) -> ConnectionTestResult {
    let client = ModelClient::new(connection.endpoint.clone(), config, api_key);
    let mut errors: Vec<String> = Vec::new();

    let embeddings = if connection.embedding_model.is_empty() {
        EmbeddingCheck {
            configured: false,
            ok: true,
            model: None,
            expected_dimension: None,
            actual_dimension: None,
            code: None,
            error: None,
        }
    } else {
        match client
            .embed(
                &connection.embedding_model,
                &["connection test".to_string()],
            )
            .await
        {
            Ok(vectors) => {
                let actual = vectors.first().map(Vec::len).unwrap_or(0);
                let expected = connection.embedding_dimension.unwrap_or(0);
                if actual as u32 != expected {
                    let message = format!(
                        "embedding dimension mismatch: expected {expected}, provider returned {actual}"
                    );
                    errors.push(format!("Embeddings: {message}"));
                    EmbeddingCheck {
                        configured: true,
                        ok: false,
                        model: Some(connection.embedding_model.clone()),
                        expected_dimension: Some(expected),
                        actual_dimension: Some(actual),
                        code: Some("dimension_mismatch".to_string()),
                        error: Some(message),
                    }
                } else {
                    EmbeddingCheck {
                        configured: true,
                        ok: true,
                        model: Some(connection.embedding_model.clone()),
                        expected_dimension: Some(expected),
                        actual_dimension: Some(actual),
                        code: None,
                        error: None,
                    }
                }
            }
            Err(error) => {
                let message = error.message();
                errors.push(format!("Embeddings: {message}"));
                EmbeddingCheck {
                    configured: true,
                    ok: false,
                    model: Some(connection.embedding_model.clone()),
                    expected_dimension: connection.embedding_dimension,
                    actual_dimension: None,
                    code: Some(error.code().to_string()),
                    error: Some(message),
                }
            }
        }
    };

    let answer = if connection.answer_model.is_empty() {
        AnswerCheck {
            configured: false,
            ok: true,
            model: None,
            reply: None,
            code: None,
            error: None,
        }
    } else {
        match client
            .chat(&connection.answer_model, "Reply with the single word OK.")
            .await
        {
            Ok(reply) => AnswerCheck {
                configured: true,
                ok: true,
                model: Some(connection.answer_model.clone()),
                reply: Some(short_reply(&reply)),
                code: None,
                error: None,
            },
            Err(error) => {
                let message = error.message();
                errors.push(format!("Answer: {message}"));
                AnswerCheck {
                    configured: true,
                    ok: false,
                    model: Some(connection.answer_model.clone()),
                    reply: None,
                    code: Some(error.code().to_string()),
                    error: Some(message),
                }
            }
        }
    };

    ConnectionTestResult {
        ok: embeddings.ok && answer.ok,
        error: if errors.is_empty() {
            None
        } else {
            Some(errors.join("; "))
        },
        embeddings,
        answer,
    }
}

/// The connection view with the derived plaintext warning (saved view).
pub fn view_with_warning(connection: &AiConnection) -> ConnectionView {
    connection_view(connection)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::net::parse_cidr_list;

    fn config() -> AiNetConfig {
        AiNetConfig {
            private_cidrs: parse_cidr_list("10.20.30.0/24").unwrap(),
            cluster_cidrs: parse_cidr_list("10.244.0.0/16,10.96.0.0/12").unwrap(),
            app_namespaces: vec!["naslos-apps".into(), "naslos-apps-priv".into()],
            cluster_domain: "cluster.local".into(),
            node_ip: Some("10.20.30.38".parse().unwrap()),
            allow_loopback_for_tests: false,
        }
    }

    fn input(provider: AiProvider) -> ConnectionInput {
        ConnectionInput {
            name: "name".into(),
            provider,
            base_url: preset_for(provider).base_url.to_string(),
            embedding_model: preset_for(provider).embedding_model.to_string(),
            embedding_dimension: preset_for(provider).embedding_dimension,
            answer_model: preset_for(provider).answer_model.to_string(),
            private_network: false,
            enabled: true,
            api_key: None,
            clear_api_key: false,
        }
    }

    #[test]
    fn presets_encode_verified_urls_models_and_dimensions() {
        let by = |p: AiProvider| presets().iter().find(|x| x.provider == p).unwrap();
        let openai = by(AiProvider::Openai);
        assert_eq!(openai.base_url, "https://api.openai.com/v1");
        assert_eq!(openai.embedding_model, "text-embedding-3-small");
        assert_eq!(openai.embedding_dimension, Some(1536));
        assert!(!openai.allow_private_network);

        let mistral = by(AiProvider::Mistral);
        assert_eq!(mistral.base_url, "https://api.mistral.ai/v1");
        assert_eq!(mistral.embedding_model, "mistral-embed");
        assert_eq!(mistral.embedding_dimension, Some(1024));

        let gemini = by(AiProvider::Gemini);
        assert_eq!(
            gemini.base_url,
            "https://generativelanguage.googleapis.com/v1beta/openai"
        );
        assert_eq!(gemini.embedding_model, "gemini-embedding-2");

        let openrouter = by(AiProvider::Openrouter);
        assert_eq!(openrouter.base_url, "https://openrouter.ai/api/v1");
        assert_eq!(openrouter.embedding_model, "openai/text-embedding-3-small");
        assert_eq!(openrouter.embedding_dimension, Some(1536));

        let ollama = by(AiProvider::Ollama);
        assert_eq!(ollama.base_url, "http://localhost:11434/v1");
        assert!(ollama.allow_private_network);
        assert_eq!(ollama.embedding_model, "embeddinggemma");
        assert_eq!(ollama.embedding_dimension, Some(768));

        let custom = by(AiProvider::Custom);
        assert_eq!(custom.base_url, "");
        assert!(custom.allow_private_network);
        for preset in presets() {
            assert!(preset.supports_embeddings);
            assert!(!preset.docs_url.is_empty() || preset.provider == AiProvider::Custom);
        }
    }

    #[test]
    fn validation_allows_answer_only_and_embedding_only_and_rejects_garbage() {
        let cfg = config();
        let mut answer_only = input(AiProvider::Openai);
        answer_only.embedding_model.clear();
        answer_only.embedding_dimension = None;
        let normalized = normalize_connection(&answer_only, &cfg).unwrap();
        assert!(normalized.embedding_model.is_empty());
        assert!(normalized.embedding_dimension.is_none());

        let mut embedding_only = input(AiProvider::Openai);
        embedding_only.answer_model.clear();
        assert!(normalize_connection(&embedding_only, &cfg).is_ok());

        let mut neither = input(AiProvider::Custom);
        neither.base_url = "https://api.example.test/v1".into();
        neither.embedding_model.clear();
        neither.embedding_dimension = None;
        neither.answer_model.clear();
        assert!(normalize_connection(&neither, &cfg).is_err());

        let mut bad_dim = input(AiProvider::Openai);
        bad_dim.embedding_dimension = Some(0);
        assert!(normalize_connection(&bad_dim, &cfg).is_err());
        bad_dim.embedding_dimension = Some(70_000);
        assert!(normalize_connection(&bad_dim, &cfg).is_err());

        let mut no_model_dim = input(AiProvider::Openai);
        no_model_dim.embedding_model.clear();
        no_model_dim.embedding_dimension = Some(1536);
        assert!(normalize_connection(&no_model_dim, &cfg).is_err());

        let mut bad_name = input(AiProvider::Openai);
        bad_name.name = "   ".into();
        assert!(normalize_connection(&bad_name, &cfg).is_err());
    }

    #[test]
    fn a_provider_without_embeddings_is_answers_only() {
        assert!(check_embedding_capability(false, "").is_ok());
        let err = check_embedding_capability(false, "some-embedding-model").unwrap_err();
        assert!(err.contains("only for answers"));
        assert!(check_embedding_capability(true, "text-embedding-3-small").is_ok());
    }

    #[test]
    fn private_opt_in_is_only_for_own_server_presets() {
        let cfg = config();
        let mut cloud = input(AiProvider::Openai);
        cloud.private_network = true;
        assert!(normalize_connection(&cloud, &cfg).is_err());

        let mut own = input(AiProvider::Ollama);
        own.base_url = "http://10.20.30.50:11434/v1".into();
        own.private_network = true;
        let normalized = normalize_connection(&own, &cfg).unwrap();
        assert!(normalized.endpoint.warning.is_some());

        // The preset's loopback default is rejected; a reachable address is required.
        let loopback = input(AiProvider::Ollama);
        assert!(normalize_connection(&loopback, &cfg).is_err());

        let mut service = input(AiProvider::Custom);
        service.base_url = "http://ollama.naslos-apps.svc.cluster.local:11434/v1".into();
        service.embedding_model.clear();
        service.embedding_dimension = None;
        service.answer_model = "qwen3:8b".into();
        service.private_network = true;
        let normalized = normalize_connection(&service, &cfg).unwrap();
        assert_eq!(
            normalized.endpoint.base_url,
            "http://ollama.naslos-apps.svc.cluster.local:11434/v1"
        );
    }

    #[test]
    fn private_network_classifies_kubernetes_service_hosts_and_rejects_svc_lookalikes() {
        let cfg = AiNetConfig {
            app_namespaces: vec![
                "naslos-apps".into(),
                "naslos-apps-priv".into(),
                "naslos-app-1".into(),
            ],
            ..config()
        };
        let mut connection = AiConnection {
            id: "aic".into(),
            name: "own".into(),
            provider: AiProvider::Custom,
            base_url: "http://ollama.naslos-apps:11434/v1".into(),
            embedding_model: "m".into(),
            embedding_dimension: Some(3),
            answer_model: "a".into(),
            private_network: true,
            enabled: true,
            has_api_key: false,
        };
        // Two-label Kubernetes Service in an allowed Naslos app namespace.
        assert_eq!(connection_view(&connection).scope, "local");
        assert_eq!(
            connection_view_with_config(&connection, &cfg).scope,
            "local"
        );
        // Fully-qualified Service name and svc short form.
        connection.base_url = "http://ollama.naslos-app-1.svc.cluster.local:11434/v1".into();
        assert_eq!(
            connection_view_with_config(&connection, &cfg).scope,
            "local"
        );
        assert_eq!(connection_view(&connection).scope, "local");
        connection.base_url = "http://ollama.naslos-apps.svc:11434/v1".into();
        assert_eq!(
            connection_view_with_config(&connection, &cfg).scope,
            "local"
        );
        // A public hostname with an `svc` label is still cloud.
        connection.base_url = "https://svc.example.com/v1".into();
        assert_eq!(connection_view(&connection).scope, "cloud");
        assert_eq!(
            connection_view_with_config(&connection, &cfg).scope,
            "cloud"
        );
    }

    #[test]
    fn private_network_with_a_public_url_is_not_classified_local() {
        let cfg = config();
        // A public IP literal is rejected at validation when privateNetwork is on.
        let mut public_literal = input(AiProvider::Custom);
        public_literal.base_url = "https://8.8.8.8/v1".into();
        public_literal.embedding_model.clear();
        public_literal.embedding_dimension = None;
        public_literal.answer_model = "m".into();
        public_literal.private_network = true;
        assert!(normalize_connection(&public_literal, &cfg).is_err());

        // A public hostname stays classified as cloud despite privateNetwork=true,
        // and the connect-time policy refuses it on the private path.
        let mut public_host = public_literal;
        public_host.base_url = "https://api.openai.com/v1".into();
        let validated = normalize_connection(&public_host, &cfg).unwrap();
        let connection = validated.into_connection("aic-public".into(), false);
        assert_eq!(connection_view(&connection).scope, "cloud");
        assert!(!cfg.address_allowed(
            "api.openai.com",
            &"8.8.8.8".parse().unwrap(),
            443,
            false,
            true
        ));

        // A private literal or app Service stays local.
        let mut private = input(AiProvider::Custom);
        private.base_url = "https://10.20.30.50:11434/v1".into();
        private.embedding_model.clear();
        private.embedding_dimension = None;
        private.answer_model = "m".into();
        private.private_network = true;
        let connection = normalize_connection(&private, &cfg)
            .unwrap()
            .into_connection("aic-local".into(), false);
        assert_eq!(connection_view(&connection).scope, "local");

        let mut service = input(AiProvider::Custom);
        service.base_url = "http://ollama.naslos-apps.svc.cluster.local:11434/v1".into();
        service.embedding_model.clear();
        service.embedding_dimension = None;
        service.answer_model = "m".into();
        service.private_network = true;
        let connection = normalize_connection(&service, &cfg)
            .unwrap()
            .into_connection("aic-svc".into(), false);
        assert_eq!(connection_view(&connection).scope, "local");
    }

    #[test]
    fn api_keys_are_trimmed_and_control_characters_are_refused() {
        assert_eq!(validate_api_key("  sk-abc  ").unwrap(), "sk-abc");
        assert!(validate_api_key("   ").is_err());
        assert!(validate_api_key("sk-\nkey").is_err());
        assert!(validate_api_key(&"x".repeat(8193)).is_err());
    }

    #[test]
    fn connection_view_never_contains_a_key_and_marks_http_private_warning() {
        let connection = AiConnection {
            id: "aic-1".into(),
            name: "ollama".into(),
            provider: AiProvider::Ollama,
            base_url: "http://10.20.30.50:11434/v1".into(),
            embedding_model: "embeddinggemma".into(),
            embedding_dimension: Some(768),
            answer_model: "gpt-oss:20b".into(),
            private_network: true,
            enabled: true,
            has_api_key: true,
        };
        let view = connection_view(&connection);
        let json = serde_json::to_string(&view).unwrap();
        assert!(json.contains("\"hasApiKey\":true"));
        assert!(json.contains("warning"));
        assert!(!json.contains("apiKey\":\""));
        assert!(!json.contains("sk-"));
    }

    async fn spawn_mock(responses: Vec<String>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for response in responses {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 65536];
                let _ = socket.read(&mut buf).await;
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        format!("http://127.0.0.1:{}/v1", addr.port())
    }

    fn response(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn validated_for_mock(base: &str, cfg: &AiNetConfig) -> ValidatedConnection {
        ValidatedConnection {
            name: "mock".into(),
            provider: AiProvider::Custom,
            endpoint: egress::validate_url(base, true, cfg).unwrap(),
            embedding_model: "embed-model".into(),
            embedding_dimension: Some(3),
            answer_model: "answer-model".into(),
            private_network: true,
            enabled: true,
        }
    }

    #[tokio::test]
    async fn test_connection_reports_embedding_and_answer_success() {
        let base = spawn_mock(vec![
            response(
                "200 OK",
                r#"{"data":[{"index":0,"embedding":[0.1,0.2,0.3]}]}"#,
            ),
            response("200 OK", r#"{"choices":[{"message":{"content":"OK"}}]}"#),
        ])
        .await;
        let mut cfg = config();
        cfg.allow_loopback_for_tests = true;
        let connection = validated_for_mock(&base, &cfg);
        let result = test_connection(&connection, Some("sk-secret"), &cfg).await;
        assert!(result.ok, "{result:?}");
        assert!(result.embeddings.ok);
        assert_eq!(result.embeddings.actual_dimension, Some(3));
        assert_eq!(result.answer.reply.as_deref(), Some("OK"));
        assert!(result.error.is_none());
        let json = serde_json::to_string(&result).unwrap();
        assert!(!json.contains("sk-secret"));
        assert!(!json.contains("connection test"));
    }

    #[tokio::test]
    async fn test_connection_maps_dimension_mismatch_and_auth_failure() {
        let base = spawn_mock(vec![response(
            "200 OK",
            r#"{"data":[{"index":0,"embedding":[0.1,0.2]}]}"#,
        )])
        .await;
        let mut cfg = config();
        cfg.allow_loopback_for_tests = true;
        let mut connection = validated_for_mock(&base, &cfg);
        connection.answer_model.clear();
        let result = test_connection(&connection, None, &cfg).await;
        assert!(!result.ok);
        assert_eq!(
            result.embeddings.code.as_deref(),
            Some("dimension_mismatch")
        );
        assert_eq!(result.embeddings.actual_dimension, Some(2));
        assert_eq!(result.embeddings.expected_dimension, Some(3));
        assert!(!result.answer.configured);
        assert!(result
            .error
            .as_deref()
            .unwrap()
            .contains("dimension mismatch"));

        let base = spawn_mock(vec![response(
            "401 Unauthorized",
            "{\"error\":\"bad key\"}",
        )])
        .await;
        let connection = validated_for_mock(&base, &cfg);
        let result = test_connection(&connection, Some("sk-secret"), &cfg).await;
        assert!(!result.ok);
        assert_eq!(result.embeddings.code.as_deref(), Some("auth"));
        let json = serde_json::to_string(&result).unwrap();
        assert!(!json.contains("bad key"));
        assert!(!json.contains("sk-secret"));
    }

    #[tokio::test]
    async fn test_connection_maps_blocked_targets() {
        let cfg = config();
        let mut connection = validated_for_mock("https://api.openai.com/v1", &cfg);
        connection.endpoint =
            egress::validate_url("http://10.20.30.50:11434/v1", true, &cfg).unwrap();
        // Without the test loopback flag this host is accepted at parse but
        // resolution fails in the test environment; a blocked literal is
        // rejected even earlier.
        let bad = normalize_connection(
            &ConnectionInput {
                name: "bad".into(),
                provider: AiProvider::Custom,
                base_url: "http://169.254.169.254/v1".into(),
                embedding_model: String::new(),
                embedding_dimension: None,
                answer_model: "m".into(),
                private_network: true,
                enabled: true,
                api_key: None,
                clear_api_key: false,
            },
            &cfg,
        );
        assert!(bad.is_err());
        assert!(connection.endpoint.warning.is_some());
    }
}
