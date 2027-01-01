//! Admin-only AI model-connection handlers (FR-RAG-01..05, C1).
//!
//! No handler ever returns an API key: responses carry only the server-owned
//! `hasApiKey` flag. Keys are written/read/deleted in `naslos-keys` Secrets via
//! the Kubernetes client, and parse errors are generic so a malformed key can
//! never be echoed back. The generic audit middleware records saves, deletes
//! and tests by route/action without a request body.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::Response;

use crate::ai::{self, ConnectionInput, ConnectionTestInput, ValidatedConnection};
use crate::auth::UserInfo;
use crate::json;
use crate::node_settings::{AiConnection, AiSettings};
use crate::state::AppState;

fn err(status: StatusCode, message: impl Into<String>) -> Response {
    json(status, serde_json::json!({ "error": message.into() }))
}

/// MCP tokens are not allowed to manage model connections or keys, even if a
/// token carries the full scope. The AI routes are also not MCP tools.
fn reject_mcp(user: &UserInfo) -> Result<(), Response> {
    if user.username.starts_with("mcp:") {
        return Err(err(
            StatusCode::FORBIDDEN,
            "MCP tokens cannot manage AI model connections",
        ));
    }
    Ok(())
}

/// Parse a JSON body without echoing serde's error (which can include a
/// malformed field value such as a numeric API key).
#[allow(clippy::result_large_err)]
async fn read_body<T: serde::de::DeserializeOwned>(body: Body) -> Result<T, Response> {
    let bytes = axum::body::to_bytes(body, 1 << 20)
        .await
        .map_err(|_| err(StatusCode::BAD_REQUEST, "invalid request body"))?;
    serde_json::from_slice(&bytes).map_err(|_| err(StatusCode::BAD_REQUEST, "invalid request body"))
}

fn key_store_unavailable(state: &AppState) -> Option<Response> {
    if state.kube.is_none() {
        Some(err(
            StatusCode::SERVICE_UNAVAILABLE,
            "the Kubernetes client is unavailable, so the API key cannot be stored",
        ))
    } else {
        None
    }
}

fn intern_key_error(message: String) -> Response {
    if message.contains("unavailable") {
        err(StatusCode::SERVICE_UNAVAILABLE, message)
    } else {
        err(StatusCode::INTERNAL_SERVER_ERROR, message)
    }
}

fn new_connection_id(existing: &[AiConnection]) -> Result<String, String> {
    loop {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).map_err(|e| format!("generating a connection id: {e}"))?;
        let id = format!(
            "aic-{}",
            bytes
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        );
        if !existing.iter().any(|connection| connection.id == id) {
            return Ok(id);
        }
    }
}

fn normalized_saved_base_url(
    saved: &AiConnection,
    config: &crate::ai::AiNetConfig,
) -> Option<String> {
    crate::ai::egress::validate_url(&saved.base_url, saved.private_network, config)
        .ok()
        .map(|endpoint| endpoint.base_url)
}

/// Whether a normalized draft still points at the same saved connection
/// identity `(provider, normalized base URL, private network)`.
fn endpoint_identity_matches_saved(
    validated: &ValidatedConnection,
    saved: &AiConnection,
    config: &crate::ai::AiNetConfig,
) -> bool {
    validated.provider == saved.provider
        && validated.private_network == saved.private_network
        && normalized_saved_base_url(saved, config).as_deref()
            == Some(validated.endpoint.base_url.as_str())
}

fn validated_from_saved(
    saved: &AiConnection,
    state: &AppState,
) -> Result<ValidatedConnection, String> {
    let input = ConnectionInput {
        name: saved.name.clone(),
        provider: saved.provider,
        base_url: saved.base_url.clone(),
        embedding_model: saved.embedding_model.clone(),
        embedding_dimension: saved.embedding_dimension,
        answer_model: saved.answer_model.clone(),
        private_network: saved.private_network,
        enabled: saved.enabled,
        api_key: None,
        clear_api_key: false,
    };
    ai::normalize_connection(&input, &state.ai_net)
}

fn load_settings(state: &AppState) -> Result<AiSettings, Response> {
    state
        .node_settings
        .require_loaded()
        .map_err(|e| err(StatusCode::SERVICE_UNAVAILABLE, e))?;
    Ok(state.node_settings.ai())
}

/// `GET /api/ai/connections` — metadata, `hasApiKey` flags and preset defaults.
pub async fn connections_get(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
) -> Response {
    if let Err(response) = reject_mcp(&user) {
        return response;
    }
    let settings = match load_settings(&state) {
        Ok(settings) => settings,
        Err(response) => return response,
    };
    let connections: Vec<ai::ConnectionView> = settings
        .connections
        .iter()
        .map(|connection| ai::connection_view_with_config(connection, &state.ai_net))
        .collect();
    json(
        StatusCode::OK,
        serde_json::json!({
            "connections": connections,
            "presets": ai::presets(),
        }),
    )
}

/// `POST /api/ai/connections` — create; an optional `apiKey` is write-only.
pub async fn connection_post(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
    body: Body,
) -> Response {
    if let Err(response) = reject_mcp(&user) {
        return response;
    }
    let input: ConnectionInput = match read_body(body).await {
        Ok(input) => input,
        Err(response) => return response,
    };
    let mut settings = match load_settings(&state) {
        Ok(settings) => settings,
        Err(response) => return response,
    };
    let validated = match ai::normalize_connection(&input, &state.ai_net) {
        Ok(validated) => validated,
        Err(message) => return err(StatusCode::BAD_REQUEST, message),
    };
    let api_key = match input.api_key_value() {
        Some(key) => match ai::validate_api_key(&key) {
            Ok(key) => Some(key),
            Err(message) => return err(StatusCode::BAD_REQUEST, message),
        },
        None => None,
    };
    if api_key.is_some() {
        if let Some(response) = key_store_unavailable(&state) {
            return response;
        }
    }
    let id = match new_connection_id(&settings.connections) {
        Ok(id) => id,
        Err(message) => return err(StatusCode::INTERNAL_SERVER_ERROR, message),
    };
    if let Some(key) = api_key.as_deref() {
        if let Err(message) = ai::write_api_key(&state, &id, key).await {
            return intern_key_error(message);
        }
    }
    let connection = validated.into_connection(id, api_key.is_some());
    settings.connections.push(connection.clone());
    if let Err(message) = state.node_settings.update_ai(settings) {
        if api_key.is_some() {
            if let Err(cleanup) = ai::delete_api_key(&state, &connection.id).await {
                tracing::warn!("could not roll back the AI API key Secret: {cleanup}");
            }
        }
        return err(StatusCode::INTERNAL_SERVER_ERROR, message);
    }
    json(
        StatusCode::CREATED,
        serde_json::json!({ "connection": ai::connection_view_with_config(&connection, &state.ai_net) }),
    )
}

/// `PUT /api/ai/connections/{id}` — update; a blank/omitted `apiKey` keeps the
/// stored Secret, `clearApiKey` removes it.
pub async fn connection_put(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
    Path(id): Path<String>,
    body: Body,
) -> Response {
    if let Err(response) = reject_mcp(&user) {
        return response;
    }
    let input: ConnectionInput = match read_body(body).await {
        Ok(input) => input,
        Err(response) => return response,
    };
    let mut settings = match load_settings(&state) {
        Ok(settings) => settings,
        Err(response) => return response,
    };
    let Some(position) = settings
        .connections
        .iter()
        .position(|connection| connection.id == id)
    else {
        return err(StatusCode::NOT_FOUND, "no such model connection");
    };
    let existing = settings.connections[position].clone();
    let validated = match ai::normalize_connection(&input, &state.ai_net) {
        Ok(validated) => validated,
        Err(message) => return err(StatusCode::BAD_REQUEST, message),
    };
    let new_key = match input.api_key_value() {
        Some(key) => match ai::validate_api_key(&key) {
            Ok(key) => Some(key),
            Err(message) => return err(StatusCode::BAD_REQUEST, message),
        },
        None => None,
    };
    if input.clear_api_key && new_key.is_some() {
        return err(
            StatusCode::BAD_REQUEST,
            "supply either apiKey or clearApiKey, not both",
        );
    }
    let identity_changed = !endpoint_identity_matches_saved(&validated, &existing, &state.ai_net);
    if existing.has_api_key && identity_changed && new_key.is_none() && !input.clear_api_key {
        return err(
            StatusCode::BAD_REQUEST,
            "re-enter the API key when changing the provider or endpoint, or set clearApiKey",
        );
    }
    let has_api_key = if new_key.is_some() {
        if let Some(response) = key_store_unavailable(&state) {
            return response;
        }
        true
    } else if input.clear_api_key {
        false
    } else {
        existing.has_api_key
    };
    let previous_settings = settings.clone();
    let connection = validated.into_connection(id.clone(), has_api_key);
    settings.connections[position] = connection.clone();
    if identity_changed {
        // Consent is bound to the connection endpoint; a changed endpoint
        // invalidates every dataset's recorded consent for this connection.
        for dataset in &mut settings.datasets {
            if dataset.embedding_connection_id == id
                || dataset
                    .cloud_consent
                    .as_ref()
                    .is_some_and(|consent| consent.connection_id == id)
            {
                dataset.cloud_consent = None;
            }
            if dataset.answer_connection_id == id
                || dataset
                    .answer_cloud_consent
                    .as_ref()
                    .is_some_and(|consent| consent.connection_id == id)
            {
                dataset.answer_cloud_consent = None;
            }
        }
    }
    // Save metadata first, then mutate the Secret. If the Secret operation
    // fails, restore the previous metadata so the hasApiKey flag and the
    // Secret stay consistent.
    if let Err(message) = state.node_settings.update_ai(settings) {
        return err(StatusCode::INTERNAL_SERVER_ERROR, message);
    }
    let key_result = if let Some(key) = new_key.as_deref() {
        ai::write_api_key(&state, &id, key).await
    } else if input.clear_api_key {
        ai::delete_api_key(&state, &id).await
    } else {
        Ok(())
    };
    if let Err(message) = key_result {
        if let Err(rollback) = state.node_settings.update_ai(previous_settings) {
            tracing::warn!(
                "could not restore AI connection metadata after a key store failure: {rollback}"
            );
        }
        return intern_key_error(message);
    }
    json(
        StatusCode::OK,
        serde_json::json!({ "connection": ai::connection_view_with_config(&connection, &state.ai_net) }),
    )
}

/// `DELETE /api/ai/connections/{id}` — remove metadata and the managed key.
pub async fn connection_delete(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
    Path(id): Path<String>,
) -> Response {
    if let Err(response) = reject_mcp(&user) {
        return response;
    }
    let mut settings = match load_settings(&state) {
        Ok(settings) => settings,
        Err(response) => return response,
    };
    let Some(position) = settings
        .connections
        .iter()
        .position(|connection| connection.id == id)
    else {
        return err(StatusCode::NOT_FOUND, "no such model connection");
    };
    settings.connections.remove(position);
    if let Err(message) = state.node_settings.update_ai(settings) {
        return err(StatusCode::INTERNAL_SERVER_ERROR, message);
    }
    if let Err(message) = ai::delete_api_key(&state, &id).await {
        tracing::warn!("could not delete the AI API key Secret for {id}: {message}");
    }
    json(StatusCode::OK, serde_json::json!({ "status": "deleted" }))
}

/// `POST /api/ai/connections/test` — test the form draft before saving.
/// A blank `apiKey` on an edit reuses the stored Secret named by `id`.
pub async fn connection_test_draft(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
    body: Body,
) -> Response {
    if let Err(response) = reject_mcp(&user) {
        return response;
    }
    let input: ConnectionTestInput = match read_body(body).await {
        Ok(input) => input,
        Err(response) => return response,
    };
    let validated = match ai::normalize_connection(&input.connection, &state.ai_net) {
        Ok(validated) => validated,
        Err(message) => return err(StatusCode::BAD_REQUEST, message),
    };
    let mut api_key = match input.connection.api_key_value() {
        Some(key) => match ai::validate_api_key(&key) {
            Ok(key) => Some(key),
            Err(message) => return err(StatusCode::BAD_REQUEST, message),
        },
        None => None,
    };
    if api_key.is_none() {
        if let Some(id) = input.id.as_deref().filter(|id| !id.is_empty()) {
            let settings = match load_settings(&state) {
                Ok(settings) => settings,
                Err(response) => return response,
            };
            if let Some(saved) = settings.connections.iter().find(|c| c.id == id) {
                if saved.has_api_key {
                    if !endpoint_identity_matches_saved(&validated, saved, &state.ai_net) {
                        return err(
                            StatusCode::BAD_REQUEST,
                            "re-enter the API key when changing the provider or endpoint",
                        );
                    }
                    match ai::load_api_key(&state, id).await {
                        Ok(key) => api_key = key,
                        Err(message) => return intern_key_error(message),
                    }
                }
            }
        }
    }
    let result = ai::test_connection(&validated, api_key.as_deref(), &state.ai_net).await;
    json(
        StatusCode::OK,
        serde_json::to_value(result).unwrap_or_default(),
    )
}

/// `POST /api/ai/connections/{id}/test` — test the saved connection.
pub async fn connection_test_saved(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
    Path(id): Path<String>,
) -> Response {
    if let Err(response) = reject_mcp(&user) {
        return response;
    }
    let settings = match load_settings(&state) {
        Ok(settings) => settings,
        Err(response) => return response,
    };
    let Some(saved) = settings.connections.iter().find(|c| c.id == id) else {
        return err(StatusCode::NOT_FOUND, "no such model connection");
    };
    let validated = match validated_from_saved(saved, &state) {
        Ok(validated) => validated,
        Err(message) => return err(StatusCode::BAD_REQUEST, message),
    };
    let mut api_key = None;
    if saved.has_api_key {
        match ai::load_api_key(&state, &id).await {
            Ok(key) => api_key = key,
            Err(message) => return intern_key_error(message),
        }
    }
    let result = ai::test_connection(&validated, api_key.as_deref(), &state.ai_net).await;
    json(
        StatusCode::OK,
        serde_json::to_value(result).unwrap_or_default(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{Request, StatusCode};
    use axum::Router;
    use tower::ServiceExt;

    fn admin_request(method: &str, uri: &str, body: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .extension(Arc::new(UserInfo {
                username: "admin".into(),
                groups: vec!["naslos_admins".into()],
                email: String::new(),
                display_name: String::new(),
            }));
        if body.is_some() {
            builder = builder.header("content-type", "application/json");
        }
        match body {
            Some(text) => builder.body(Body::from(text.to_string())),
            None => builder.body(Body::empty()),
        }
        .unwrap()
    }

    async fn body_json(response: Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn app() -> (Router, Arc<AppState>) {
        let state = Arc::new(AppState::for_test("test-secret"));
        (crate::server::internal_router(state.clone()), state)
    }

    fn openai_body(extra: &str) -> String {
        format!(
            r#"{{"name":"openai-main","provider":"openai","baseUrl":"https://api.openai.com/v1","embeddingModel":"text-embedding-3-small","embeddingDimension":1536,"answerModel":"gpt-6-luna","privateNetwork":false,"enabled":true{extra}}}"#
        )
    }

    #[tokio::test]
    async fn list_returns_presets_and_never_keys() {
        let (app, _) = app();
        let resp = app
            .oneshot(admin_request("GET", "/api/ai/connections", None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["connections"], serde_json::json!([]));
        assert_eq!(body["presets"].as_array().unwrap().len(), 6);
        for preset in body["presets"].as_array().unwrap() {
            assert!(preset["provider"].is_string());
            assert!(preset["baseUrl"].is_string());
        }
    }

    #[tokio::test]
    async fn create_update_clear_and_delete_without_a_key() {
        let (app, state) = app();
        let resp = app
            .clone()
            .oneshot(admin_request(
                "POST",
                "/api/ai/connections",
                Some(&openai_body("")),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let body = body_json(resp).await;
        let id = body["connection"]["id"].as_str().unwrap().to_string();
        assert_eq!(body["connection"]["hasApiKey"], false);
        assert!(body["connection"].get("apiKey").is_none());
        assert_eq!(state.node_settings.ai().connections.len(), 1);
        assert_eq!(
            state.node_settings.get().version,
            crate::node_settings::SCHEMA_VERSION
        );

        let put = r#"{"name":"renamed","provider":"openai","baseUrl":"https://api.openai.com/v1","embeddingModel":"","embeddingDimension":null,"answerModel":"gpt-6-luna","privateNetwork":false,"enabled":false}"#;
        let resp = app
            .clone()
            .oneshot(admin_request(
                "PUT",
                &format!("/api/ai/connections/{id}"),
                Some(put),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["connection"]["name"], "renamed");
        assert_eq!(body["connection"]["embeddingModel"], "");
        assert_eq!(body["connection"]["enabled"], false);

        let resp = app
            .clone()
            .oneshot(admin_request(
                "DELETE",
                &format!("/api/ai/connections/{id}"),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(state.node_settings.ai().connections.is_empty());

        let resp = app
            .oneshot(admin_request(
                "DELETE",
                &format!("/api/ai/connections/{id}"),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn validation_rejects_unsafe_urls_and_private_opt_in_on_cloud() {
        let (app, _) = app();
        for body in [
            r#"{"name":"bad","provider":"openai","baseUrl":"http://api.openai.com/v1","embeddingModel":"x","embeddingDimension":1536,"answerModel":"y","privateNetwork":false,"enabled":true}"#,
            r#"{"name":"bad","provider":"openai","baseUrl":"https://127.0.0.1/v1","embeddingModel":"x","embeddingDimension":1536,"answerModel":"y","privateNetwork":false,"enabled":true}"#,
            r#"{"name":"bad","provider":"openai","baseUrl":"https://169.254.169.254/v1","embeddingModel":"x","embeddingDimension":1536,"answerModel":"y","privateNetwork":false,"enabled":true}"#,
            r#"{"name":"bad","provider":"openai","baseUrl":"https://api.openai.com/v1","embeddingModel":"x","embeddingDimension":1536,"answerModel":"y","privateNetwork":true,"enabled":true}"#,
            r#"{"name":"bad","provider":"ollama","baseUrl":"http://localhost:11434/v1","embeddingModel":"embeddinggemma","embeddingDimension":768,"answerModel":"x","privateNetwork":true,"enabled":true}"#,
        ] {
            let resp = app
                .clone()
                .oneshot(admin_request("POST", "/api/ai/connections", Some(body)))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{body}");
        }
    }

    #[tokio::test]
    async fn put_rolls_back_metadata_when_the_key_write_fails() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("kubectl");
        std::fs::write(
            &script,
            "#!/bin/sh\necho 'simulated write failure' >&2\nexit 1\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let state = Arc::new(AppState {
            kube: Some(Arc::new(crate::kube::Client::with_binary(
                script.to_str().unwrap(),
                "naslos-apps",
            ))),
            ..AppState::for_test("test-secret")
        });
        let app = crate::server::internal_router(state.clone());
        let resp = app
            .clone()
            .oneshot(admin_request(
                "POST",
                "/api/ai/connections",
                Some(&openai_body("")),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let id = state.node_settings.ai().connections[0].id.clone();
        let with_key = openai_body(r#","apiKey":"sk-write-fails""#);
        let resp = app
            .oneshot(admin_request(
                "PUT",
                &format!("/api/ai/connections/{id}"),
                Some(&with_key),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!state.node_settings.ai().connections[0].has_api_key);
    }

    #[tokio::test]
    async fn invalid_api_key_values_are_400_not_500() {
        let (app, _) = app();
        let body = r#"{"name":"x","provider":"openai","baseUrl":"https://api.openai.com/v1","embeddingModel":"m","embeddingDimension":3,"answerModel":"a","privateNetwork":false,"enabled":true,"apiKey":"line1\nline2"}"#;
        let resp = app
            .clone()
            .oneshot(admin_request("POST", "/api/ai/connections", Some(body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let resp = app
            .oneshot(admin_request(
                "POST",
                "/api/ai/connections/test",
                Some(body),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn parse_errors_never_echo_a_malformed_key() {
        let (app, _) = app();
        let body = r#"{"name":"x","provider":"openai","baseUrl":"https://api.openai.com/v1","embeddingModel":"m","embeddingDimension":3,"answerModel":"a","privateNetwork":false,"enabled":true,"apiKey":123456789}"#;
        let resp = app
            .oneshot(admin_request("POST", "/api/ai/connections", Some(body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let text = serde_json::to_string(&body_json(resp).await).unwrap();
        assert!(!text.contains("123456789"));
    }

    #[tokio::test]
    async fn mcp_tokens_are_refused_on_ai_routes() {
        let (app, _) = app();
        let mut request = Request::builder()
            .method("GET")
            .uri("/api/ai/connections")
            .extension(Arc::new(UserInfo {
                username: "mcp:probe".into(),
                groups: vec!["naslos_admins".into()],
                email: String::new(),
                display_name: String::new(),
            }))
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(request).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let body = body_json(resp).await;
        assert!(body["error"].as_str().unwrap().contains("MCP"));

        let (app, _) = self::app();
        request = admin_request("GET", "/api/ai/connections", None);
        *request.uri_mut() = "/api/ai/connections".parse().unwrap();
        let resp = app.oneshot(request).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn api_key_is_written_to_a_secret_and_never_returned_or_exported() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("kubectl");
        let store = dir.path().join("secrets.txt");
        let script_text = format!(
            r#"#!/bin/sh
case "$1" in
  apply)
    cat >> "{store}"
    echo '{{}}'
    ;;
  get)
    if grep -q '"name":"naslos-ai-' "{store}" 2>/dev/null; then
      cat "{store}"
    else
      echo "Error from server (NotFound): secrets not found" >&2
      exit 1
    fi
    ;;
  delete)
    : > "{store}"
    echo '{{}}'
    ;;
  *) echo -n "" ;;
esac
"#,
            store = store.display()
        );
        std::fs::write(&script, script_text).unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        let state = Arc::new(AppState {
            kube: Some(Arc::new(crate::kube::Client::with_binary(
                script.to_str().unwrap(),
                "naslos-apps",
            ))),
            ..AppState::for_test("test-secret")
        });
        let app = crate::server::internal_router(state.clone());
        let body = openai_body(r#","apiKey":"sk-super-secret-value""#);
        let resp = app
            .clone()
            .oneshot(admin_request("POST", "/api/ai/connections", Some(&body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let text = serde_json::to_string(&body_json(resp).await).unwrap();
        assert!(!text.contains("sk-super-secret-value"));
        assert!(text.contains("\"hasApiKey\":true"));
        let id = state.node_settings.ai().connections[0].id.clone();
        assert!(state.node_settings.get().export().ai.connections[0]
            .name
            .contains("openai"));
        let exported = serde_json::to_string(&state.node_settings.get().export()).unwrap();
        assert!(!exported.contains("sk-super-secret-value"));
        assert!(!exported.contains("hasApiKey"));
        assert!(exported.contains("\"ai\""));
        let stored = std::fs::read_to_string(&store).unwrap();
        assert!(stored.contains("sk-super-secret-value"));
        assert!(stored.contains("naslos-ai-"));
        // The secret name is derived from the connection id, with the key only
        // in stringData, never in the API view or audit record.
        assert!(stored.contains(&format!("naslos-ai-{id}")));
        // Clearing removes the key but keeps the connection.
        let clear = r#"{"name":"openai-main","provider":"openai","baseUrl":"https://api.openai.com/v1","embeddingModel":"text-embedding-3-small","embeddingDimension":1536,"answerModel":"gpt-6-luna","privateNetwork":false,"enabled":true,"clearApiKey":true}"#;
        let resp = app
            .clone()
            .oneshot(admin_request(
                "PUT",
                &format!("/api/ai/connections/{id}"),
                Some(clear),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["connection"]["hasApiKey"], false);
        let exported = serde_json::to_string(&state.node_settings.get().export()).unwrap();
        assert!(!exported.contains("sk-super-secret-value"));
    }

    fn signed_admin_request(method: &str, uri: &str, body: Option<&str>) -> Request<Body> {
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

    #[tokio::test]
    async fn save_delete_and_test_actions_are_audited_without_keys() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = crate::server::build_router(state.clone());
        let create = app
            .clone()
            .oneshot(signed_admin_request(
                "POST",
                "/api/ai/connections",
                Some(&openai_body("")),
            ))
            .await
            .unwrap();
        assert_eq!(create.status(), StatusCode::CREATED);
        let id = state.node_settings.ai().connections[0].id.clone();
        let update = app
            .clone()
            .oneshot(signed_admin_request(
                "PUT",
                &format!("/api/ai/connections/{id}"),
                Some(&openai_body("")),
            ))
            .await
            .unwrap();
        assert_eq!(update.status(), StatusCode::OK);
        let quick_failure = app
            .clone()
            .oneshot(signed_admin_request(
                "POST",
                "/api/ai/connections/test",
                Some(
                    r#"{"name":"x","provider":"custom","baseUrl":"ftp://blocked.example","embeddingModel":"","embeddingDimension":null,"answerModel":"m","privateNetwork":false,"enabled":true,"apiKey":"sk-audit-secret"}"#,
                ),
            ))
            .await
            .unwrap();
        assert_eq!(quick_failure.status(), StatusCode::BAD_REQUEST);
        let delete = app
            .clone()
            .oneshot(signed_admin_request(
                "DELETE",
                &format!("/api/ai/connections/{id}"),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(delete.status(), StatusCode::OK);

        let records = state
            .audit
            .query(&crate::audit::AuditQuery::default())
            .unwrap()
            .records;
        let text = serde_json::to_string(&records).unwrap();
        for action in [
            "ai.connections.create",
            "ai.connections.update",
            "ai.connections.delete",
            "ai.connections.test",
        ] {
            assert!(text.contains(action), "missing audit action {action}");
        }
        assert!(!text.contains("sk-audit-secret"));
        // The id-bearing routes record the resolved connection id as target.
        assert!(text.contains(&format!("\"target\":\"{id}\"")));
    }

    fn state_with_key_store() -> (tempfile::TempDir, Arc<AppState>) {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("kubectl");
        let store = dir.path().join("secrets.txt");
        let script_text = format!(
            r#"#!/bin/sh
case "$1" in
  apply)
    cat >> "{store}"
    echo '{{}}'
    ;;
  get)
    if grep -q '"name":"naslos-ai-' "{store}" 2>/dev/null; then
      cat "{store}"
    else
      echo "Error from server (NotFound): secrets not found" >&2
      exit 1
    fi
    ;;
  delete)
    : > "{store}"
    echo '{{}}'
    ;;
  *) echo -n "" ;;
esac
"#,
            store = store.display()
        );
        std::fs::write(&script, script_text).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let state = Arc::new(AppState {
            kube: Some(Arc::new(crate::kube::Client::with_binary(
                script.to_str().unwrap(),
                "naslos-apps",
            ))),
            ..AppState::for_test("test-secret")
        });
        (dir, state)
    }

    #[tokio::test]
    async fn saved_key_is_never_sent_to_a_changed_endpoint_via_draft_test_or_put() {
        let (_dir, state) = state_with_key_store();
        let app = crate::server::internal_router(state.clone());
        let create = openai_body(r#","apiKey":"sk-old-secret""#);
        let resp = app
            .clone()
            .oneshot(admin_request("POST", "/api/ai/connections", Some(&create)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let id = state.node_settings.ai().connections[0].id.clone();

        // /test with the saved id but a different baseUrl must demand the key.
        let changed_url = format!(
            r#"{{"id":"{id}","name":"openai-main","provider":"openai","baseUrl":"https://api.mistral.ai/v1","embeddingModel":"m","embeddingDimension":3,"answerModel":"a","privateNetwork":false,"enabled":true}}"#
        );
        let resp = app
            .clone()
            .oneshot(admin_request(
                "POST",
                "/api/ai/connections/test",
                Some(&changed_url),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_json(resp).await;
        assert!(body["error"]
            .as_str()
            .unwrap()
            .contains("re-enter the API key"));

        // A changed provider (same public endpoint) is likewise refused.
        let changed_provider = format!(
            r#"{{"id":"{id}","name":"openai-main","provider":"custom","baseUrl":"https://api.openai.com/v1","embeddingModel":"m","embeddingDimension":3,"answerModel":"a","privateNetwork":false,"enabled":true}}"#
        );
        let resp = app
            .clone()
            .oneshot(admin_request(
                "POST",
                "/api/ai/connections/test",
                Some(&changed_provider),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // PUT changing the endpoint with a stored key and no apiKey/clearApiKey.
        let changed_put = r#"{"name":"openai-main","provider":"openai","baseUrl":"https://api.mistral.ai/v1","embeddingModel":"m","embeddingDimension":3,"answerModel":"a","privateNetwork":false,"enabled":true}"#;
        let resp = app
            .clone()
            .oneshot(admin_request(
                "PUT",
                &format!("/api/ai/connections/{id}"),
                Some(changed_put),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_json(resp).await;
        assert!(body["error"]
            .as_str()
            .unwrap()
            .contains("re-enter the API key"));
        assert_eq!(
            state.node_settings.ai().connections[0].base_url,
            "https://api.openai.com/v1"
        );

        // An explicit new key allows the endpoint change.
        let with_new_key = r#"{"name":"openai-main","provider":"openai","baseUrl":"https://api.mistral.ai/v1","embeddingModel":"m","embeddingDimension":3,"answerModel":"a","privateNetwork":false,"enabled":true,"apiKey":"sk-new-secret"}"#;
        let resp = app
            .clone()
            .oneshot(admin_request(
                "PUT",
                &format!("/api/ai/connections/{id}"),
                Some(with_new_key),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            state.node_settings.ai().connections[0].base_url,
            "https://api.mistral.ai/v1"
        );
        assert!(state.node_settings.ai().connections[0].has_api_key);

        // clearApiKey also allows changing the endpoint.
        let clear_and_change = r#"{"name":"openai-main","provider":"openai","baseUrl":"https://api.openai.com/v1","embeddingModel":"m","embeddingDimension":3,"answerModel":"a","privateNetwork":false,"enabled":true,"clearApiKey":true}"#;
        let resp = app
            .oneshot(admin_request(
                "PUT",
                &format!("/api/ai/connections/{id}"),
                Some(clear_and_change),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(!state.node_settings.ai().connections[0].has_api_key);
    }

    #[tokio::test]
    async fn put_clears_dataset_consents_when_the_connection_endpoint_changes() {
        let (app, state) = app();
        let resp = app
            .clone()
            .oneshot(admin_request(
                "POST",
                "/api/ai/connections",
                Some(&openai_body("")),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let id = state.node_settings.ai().connections[0].id.clone();
        let consent = crate::node_settings::CloudConsent {
            provider: crate::node_settings::AiProvider::Openai,
            connection_id: id.clone(),
            dataset: "g-docs".into(),
            dataset_name: "tank/docs".into(),
            accepted_at: Some(chrono::Utc::now()),
        };
        state
            .node_settings
            .update_ai_dataset(crate::node_settings::DatasetIndexSettings {
                dataset: "g-docs".into(),
                enabled: false,
                embedding_connection_id: id.clone(),
                answer_connection_id: id.clone(),
                cloud_consent: Some(consent.clone()),
                answer_cloud_consent: Some(consent),
                ..Default::default()
            })
            .unwrap();
        // A rename-only update preserves the consents.
        let rename = r#"{"name":"renamed","provider":"openai","baseUrl":"https://api.openai.com/v1","embeddingModel":"m","embeddingDimension":3,"answerModel":"a","privateNetwork":false,"enabled":true}"#;
        let resp = app
            .clone()
            .oneshot(admin_request(
                "PUT",
                &format!("/api/ai/connections/{id}"),
                Some(rename),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let datasets = state.node_settings.ai().datasets;
        assert!(datasets[0].cloud_consent.is_some());
        assert!(datasets[0].answer_cloud_consent.is_some());

        // Changing baseUrl clears both consents on datasets referencing the id.
        let changed = r#"{"name":"renamed","provider":"openai","baseUrl":"https://api.mistral.ai/v1","embeddingModel":"m","embeddingDimension":3,"answerModel":"a","privateNetwork":false,"enabled":true}"#;
        let resp = app
            .oneshot(admin_request(
                "PUT",
                &format!("/api/ai/connections/{id}"),
                Some(changed),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let datasets = state.node_settings.ai().datasets;
        assert!(datasets[0].cloud_consent.is_none());
        assert!(datasets[0].answer_cloud_consent.is_none());
    }

    #[tokio::test]
    async fn draft_test_rejects_an_unsafe_literal_before_any_network_call() {
        let (app, _) = app();
        let body = r#"{"name":"bad","provider":"custom","baseUrl":"http://169.254.169.254/v1","embeddingModel":"","embeddingDimension":null,"answerModel":"m","privateNetwork":true,"enabled":true}"#;
        let resp = app
            .oneshot(admin_request(
                "POST",
                "/api/ai/connections/test",
                Some(body),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }
}
