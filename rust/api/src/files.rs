//! Typed HTTP client for the naslos-files broker (the `vmd.rs` pattern).
//!
//! The broker runs as a root pod-network Service in the privileged workload
//! namespace (`naslos-files`, :9092) and serves only the API pod. The API uses
//! this client for the FR-FILE-07 quiesce/resume hooks before dataset
//! maintenance (lock, unmount/destroy, rollback, promote, pool export/destroy)
//! and after unlock.

use std::time::Duration;

/// Used when `FILES_BASE_URL` is unset; `{}` is the workload namespace.
pub const DEFAULT_BASE_URL_PATTERN: &str = "https://naslos-files.{}.svc.cluster.local:9092";

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// A files-broker failure carrying the upstream HTTP status (0 = transport).
#[derive(Debug, Clone)]
pub struct FilesError {
    pub status: u16,
    pub message: String,
}

impl std::fmt::Display for FilesError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "files broker: {}", self.message)
    }
}

impl std::error::Error for FilesError {}

/// Result of a quiesce/resume call.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct LifecycleReport {
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub dataset: String,
    #[serde(default)]
    pub operation: String,
    #[serde(default, rename = "jobsStopped")]
    pub jobs_stopped: usize,
    #[serde(default, rename = "workersEnded")]
    pub workers_ended: usize,
    #[serde(default, rename = "filesClosed")]
    pub files_closed: usize,
}

fn response_error(status: u16, body: &[u8]) -> FilesError {
    let raw = String::from_utf8_lossy(body);
    let mut msg = raw.trim().to_string();
    if let Ok(payload) = serde_json::from_slice::<std::collections::HashMap<String, String>>(body) {
        if let Some(inner) = payload.get("error") {
            if !inner.is_empty() {
                msg = inner.clone();
            }
        }
    }
    FilesError {
        status,
        message: msg,
    }
}

pub struct Client {
    base_url: String,
    token: String,
    http: reqwest::Client,
    /// Separate client without a total request timeout for streamed downloads,
    /// ZIP archives and upload chunks.
    stream_http: reqwest::Client,
}

impl Client {
    /// Build the base URL from `FILES_BASE_URL`, else the in-cluster pattern
    /// using the workload namespace.
    pub fn base_url_from_env() -> String {
        if let Ok(v) = std::env::var("FILES_BASE_URL") {
            if !v.is_empty() {
                return v.trim_end_matches('/').to_string();
            }
        }
        let ns = std::env::var("NASLOS_WORKLOAD_NAMESPACE")
            .or_else(|_| std::env::var("NASLOS_NAMESPACE"))
            .unwrap_or_else(|_| "naslos-privileged".to_string());
        DEFAULT_BASE_URL_PATTERN.replace("{}", &ns)
    }

    /// Build from the environment: base URL, `FILES_TOKEN`, `FILES_CA_FILE`.
    ///
    /// Absent configuration (all three variables empty/unset) yields
    /// `Ok(None)`. Anything partially configured is an error so the API cannot
    /// silently fail open on mandatory quiesce hooks.
    pub fn from_env() -> Result<Option<Self>, String> {
        let base = std::env::var("FILES_BASE_URL").unwrap_or_default();
        let token = std::env::var("FILES_TOKEN").unwrap_or_default();
        let ca_file = std::env::var("FILES_CA_FILE").unwrap_or_default();
        Self::from_values(&base, &token, &ca_file)
    }

    pub fn from_values(base: &str, token: &str, ca_file: &str) -> Result<Option<Self>, String> {
        let configured =
            !base.trim().is_empty() || !token.trim().is_empty() || !ca_file.trim().is_empty();
        if !configured {
            return Ok(None);
        }
        if token.trim().is_empty() {
            return Err(
                "the files broker client is partially configured: FILES_TOKEN is required when FILES_BASE_URL/FILES_CA_FILE are set"
                    .to_string(),
            );
        }
        let base_url = if base.trim().is_empty() {
            Self::base_url_from_env()
        } else {
            base.trim().to_string()
        };
        Self::new(&base_url, token, ca_file).map(Some)
    }

    pub fn new(base_url: &str, token: &str, ca_file: &str) -> Result<Self, String> {
        if base_url.starts_with("https://") && ca_file.trim().is_empty() {
            return Err(
                "FILES_CA_FILE is required for an https files broker URL; refusing to use the system roots"
                    .to_string(),
            );
        }
        let cert = if !ca_file.is_empty() {
            let pem = std::fs::read(ca_file)
                .map_err(|e| format!("reading the files broker CA {ca_file}: {e}"))?;
            let cert = reqwest::Certificate::from_pem(&pem).map_err(|e| {
                format!("the files broker CA {ca_file} contains no usable certificate: {e}")
            })?;
            Some(cert)
        } else {
            None
        };
        let client_cert = std::env::var("FILES_TLS_CLIENT_CERT").unwrap_or_default();
        let client_key = std::env::var("FILES_TLS_CLIENT_KEY").unwrap_or_default();
        if client_cert.trim().is_empty() != client_key.trim().is_empty() {
            return Err(
                "FILES_TLS_CLIENT_CERT and FILES_TLS_CLIENT_KEY must be set together".to_string(),
            );
        }
        let identity_pem = if !client_cert.trim().is_empty() {
            let mut combined = std::fs::read(client_cert.trim())
                .map_err(|e| format!("reading files client cert {client_cert}: {e}"))?;
            combined.push(b'\n');
            let key = std::fs::read(client_key.trim())
                .map_err(|e| format!("reading files client key {client_key}: {e}"))?;
            combined.extend_from_slice(&key);
            // Validate once upfront so errors surface immediately.
            let _ = reqwest::Identity::from_pem(&combined)
                .map_err(|e| format!("parsing files mTLS client identity: {e}"))?;
            Some(combined)
        } else {
            None
        };
        let build = |total_timeout: Option<Duration>| -> Result<reqwest::Client, String> {
            let mut builder = reqwest::Client::builder().connect_timeout(CONNECT_TIMEOUT);
            if let Some(t) = total_timeout {
                builder = builder.timeout(t);
            } else {
                // No total request timeout for streams, but a stalled/half-open
                // broker connection still times out on read.
                builder = builder.read_timeout(Duration::from_secs(120));
            }
            if let Some(cert) = &cert {
                builder = builder
                    .tls_built_in_root_certs(false)
                    .add_root_certificate(cert.clone());
            }
            if let Some(pem) = &identity_pem {
                let id = reqwest::Identity::from_pem(pem)
                    .map_err(|e| format!("parsing files mTLS client identity: {e}"))?;
                builder = builder.identity(id);
            }
            builder
                .build()
                .map_err(|e| format!("building the files broker HTTP client: {e}"))
        };
        let http = build(Some(DEFAULT_TIMEOUT))?;
        let stream_http = build(None)?;
        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            token: token.to_string(),
            http,
            stream_http,
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    async fn post_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<T, FilesError> {
        let mut rb = self.http.post(self.url(path)).json(body);
        if !self.token.is_empty() {
            rb = rb.bearer_auth(&self.token);
        }
        let resp = rb.send().await.map_err(|e| FilesError {
            status: 0,
            message: format!("contacting the files broker at {}: {e}", self.base_url),
        })?;
        let status = resp.status().as_u16();
        let body = resp.bytes().await.map_err(|e| FilesError {
            status: 0,
            message: format!("reading the files broker response: {e}"),
        })?;
        if !(200..300).contains(&status) {
            let raw = String::from_utf8_lossy(&body);
            let mut msg = raw.trim().to_string();
            if let Ok(payload) =
                serde_json::from_slice::<std::collections::HashMap<String, String>>(&body)
            {
                if let Some(inner) = payload.get("error") {
                    if !inner.is_empty() {
                        msg = inner.clone();
                    }
                }
            }
            return Err(FilesError {
                status,
                message: msg,
            });
        }
        serde_json::from_slice(&body).map_err(|e| FilesError {
            status: 0,
            message: format!("decoding the files broker response: {e}"),
        })
    }

    /// Stop jobs, end workers and close files for a dataset before a
    /// maintenance operation.
    pub async fn quiesce(
        &self,
        dataset: &str,
        operation: &str,
    ) -> Result<LifecycleReport, FilesError> {
        self.post_json(
            "/api/v1/quiesce",
            &serde_json::json!({ "dataset": dataset, "operation": operation }),
        )
        .await
    }

    /// Run deferred `.part` cleanup/rebuild after an unlock.
    pub async fn resume(
        &self,
        dataset: &str,
        operation: &str,
    ) -> Result<LifecycleReport, FilesError> {
        self.post_json(
            "/api/v1/resume",
            &serde_json::json!({ "dataset": dataset, "operation": operation }),
        )
        .await
    }

    /// Generic JSON POST to a broker route (viewer/roots/file operations).
    pub async fn post_json_value(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value, FilesError> {
        self.post_json(path, body).await
    }

    /// Generic JSON GET to a broker route.
    pub async fn get_json_value(&self, path: &str) -> Result<serde_json::Value, FilesError> {
        let mut rb = self.http.get(self.url(path));
        if !self.token.is_empty() {
            rb = rb.bearer_auth(&self.token);
        }
        let resp = rb.send().await.map_err(|e| FilesError {
            status: 0,
            message: format!("contacting the files broker at {}: {e}", self.base_url),
        })?;
        let status = resp.status().as_u16();
        let body = resp.bytes().await.map_err(|e| FilesError {
            status: 0,
            message: format!("reading the files broker response: {e}"),
        })?;
        if !(200..300).contains(&status) {
            return Err(response_error(status, &body));
        }
        serde_json::from_slice(&body).map_err(|e| FilesError {
            status: 0,
            message: format!("decoding the files broker response: {e}"),
        })
    }

    /// Generic JSON DELETE to a broker route.
    pub async fn delete_json_value(&self, path: &str) -> Result<serde_json::Value, FilesError> {
        let mut rb = self.http.delete(self.url(path));
        if !self.token.is_empty() {
            rb = rb.bearer_auth(&self.token);
        }
        let resp = rb.send().await.map_err(|e| FilesError {
            status: 0,
            message: format!("contacting the files broker at {}: {e}", self.base_url),
        })?;
        let status = resp.status().as_u16();
        let body = resp.bytes().await.map_err(|e| FilesError {
            status: 0,
            message: format!("reading the files broker response: {e}"),
        })?;
        if !(200..300).contains(&status) {
            return Err(response_error(status, &body));
        }
        Ok(serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null))
    }

    /// Streamed GET (download/preview): 200/206/304 pass through with headers
    /// and body intact; error statuses become `FilesError`.
    pub async fn stream_get(
        &self,
        path: &str,
        headers: &[(&str, &str)],
    ) -> Result<reqwest::Response, FilesError> {
        let mut rb = self.stream_http.get(self.url(path));
        if !self.token.is_empty() {
            rb = rb.bearer_auth(&self.token);
        }
        for (name, value) in headers {
            rb = rb.header(*name, *value);
        }
        let resp = rb.send().await.map_err(|e| FilesError {
            status: 0,
            message: format!("contacting the files broker at {}: {e}", self.base_url),
        })?;
        let status = resp.status().as_u16();
        if status == 200 || status == 206 || status == 304 || status == 416 {
            return Ok(resp);
        }
        let body = resp.bytes().await.unwrap_or_default();
        Err(response_error(status, &body))
    }

    /// Stream an upload chunk through to the broker (FR-FILE-10/11).
    pub async fn put_stream(
        &self,
        path: &str,
        body: reqwest::Body,
    ) -> Result<serde_json::Value, FilesError> {
        let mut rb = self
            .stream_http
            .put(self.url(path))
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .body(body);
        if !self.token.is_empty() {
            rb = rb.bearer_auth(&self.token);
        }
        let resp = rb.send().await.map_err(|e| FilesError {
            status: 0,
            message: format!("contacting the files broker at {}: {e}", self.base_url),
        })?;
        let status = resp.status().as_u16();
        let body = resp.bytes().await.map_err(|e| FilesError {
            status: 0,
            message: format!("reading the files broker response: {e}"),
        })?;
        if !(200..300).contains(&status) {
            return Err(response_error(status, &body));
        }
        Ok(serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null))
    }

    /// Purge >30-day trash and stale upload parts on the listed datasets.
    pub async fn purge_trash(&self, datasets: &[String]) -> Result<serde_json::Value, FilesError> {
        self.post_json_value(
            "/api/v1/files/trash/purge",
            &serde_json::json!({ "datasets": datasets }),
        )
        .await
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_requires_a_pinned_ca() {
        let err = match Client::new("https://naslos-files.naslos-privileged.svc:9092", "t", "") {
            Ok(_) => panic!("an https files URL without a CA must be refused"),
            Err(e) => e,
        };
        assert!(err.contains("FILES_CA_FILE"), "{err}");
    }

    #[test]
    fn from_values_distinguishes_unconfigured_from_broken() {
        assert!(Client::from_values("", "", "").unwrap().is_none());
        let err = Client::from_values("https://naslos-files.example:9092", "", "")
            .err()
            .expect("partial config must error");
        assert!(err.contains("FILES_TOKEN"), "{err}");
        let err = Client::from_values("https://naslos-files.example:9092", "tok", "")
            .err()
            .expect("https without CA must error");
        assert!(err.contains("FILES_CA_FILE"), "{err}");
        assert!(Client::from_values("http://127.0.0.1:9092", "tok", "")
            .unwrap()
            .is_some());
    }

    #[test]
    fn http_client_builds_without_ca() {
        let client = Client::new("http://127.0.0.1:9092", "t", "").unwrap();
        assert_eq!(client.base_url(), "http://127.0.0.1:9092");
    }

    #[tokio::test]
    async fn quiesce_posts_the_dataset_and_operation_with_the_token() {
        use axum::routing::post;
        use axum::{Json, Router};
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_route = seen.clone();
        let app = Router::new().route(
            "/api/v1/quiesce",
            post(move |headers: axum::http::HeaderMap, body: String| {
                let seen = seen_route.clone();
                async move {
                    seen.lock().unwrap().push(format!(
                        "{}|{}",
                        headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or(""),
                        body
                    ));
                    Json(serde_json::json!({
                        "status":"quiesced","dataset":"tank/data","operation":"rollback",
                        "jobsStopped":1,"workersEnded":2,"filesClosed":2
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Client::new(&format!("http://{addr}"), "tok", "").unwrap();
        let report = client.quiesce("tank/data", "rollback").await.unwrap();
        assert_eq!(report.workers_ended, 2);
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].starts_with("Bearer tok|"));
        assert!(seen[0].contains("\"dataset\":\"tank/data\""));
        assert!(seen[0].contains("\"operation\":\"rollback\""));
    }
}
