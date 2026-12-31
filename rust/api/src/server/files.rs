//! FR-FILE-07 quiesce hooks shared by the dataset/pool maintenance handlers.
//!
//! When the files broker client is configured, every maintenance operation
//! must prove the broker stopped jobs, ended workers and closed files for the
//! dataset before the agent mutates it. A broker failure fails the operation
//! with 503 rather than racing open handles (the A0 spike showed ZFS rollback
//! succeeds with an open SQLite handle and leaves readers on different data).

use crate::state::AppState;
use axum::http::StatusCode;
use axum::response::Response;

/// Ask the broker to quiesce one dataset, returning a JSON error tuple for
/// handlers that work with `(StatusCode, String)` (e.g. dataset destroy).
#[allow(clippy::result_large_err)]
pub(crate) async fn quiesce_pair(
    state: &AppState,
    dataset: &str,
    operation: &str,
) -> Result<(), (StatusCode, String)> {
    let Some(client) = state.files.as_ref() else {
        if let Some(err) = state.files_config_error.as_ref() {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                format!(
                    "the files broker client is misconfigured, refusing to {operation} {dataset} without quiescing: {err}"
                ),
            ));
        }
        return Ok(());
    };
    match client.quiesce(dataset, operation).await {
        Ok(report) => {
            tracing::info!(
                "files quiesce {operation} {}: jobs={} workers={} files={}",
                dataset,
                report.jobs_stopped,
                report.workers_ended,
                report.files_closed
            );
            Ok(())
        }
        Err(e) => Err((
            StatusCode::SERVICE_UNAVAILABLE,
            format!(
                "cannot quiesce file workers for {dataset} before {operation}; refusing to continue while files may be open: {e}"
            ),
        )),
    }
}

/// Response-shaped wrapper for route handlers.
#[allow(clippy::result_large_err)]
pub(crate) async fn quiesce(
    state: &AppState,
    dataset: &str,
    operation: &str,
) -> Result<(), Response> {
    quiesce_pair(state, dataset, operation)
        .await
        .map_err(|(status, message)| crate::json(status, serde_json::json!({ "error": message })))
}

/// Run deferred `.part` cleanup/rebuild after unlock. A failure is logged and
/// reported separately; it never undoes a successful unlock.
pub(crate) async fn resume(state: &AppState, dataset: &str, operation: &str) {
    let Some(client) = state.files.as_ref() else {
        if let Some(err) = state.files_config_error.as_ref() {
            tracing::warn!("files broker resume after {operation} for {dataset} skipped: {err}");
        }
        return;
    };
    match client.resume(dataset, operation).await {
        Ok(report) => tracing::info!(
            "files resume {operation} {}: status={}",
            dataset,
            report.status
        ),
        Err(e) => tracing::warn!("files broker resume after {operation} for {dataset} failed: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::AppState;
    use std::sync::Arc;

    fn state_with_broker(url: Option<String>) -> AppState {
        let mut state = AppState::for_test("test");
        state.files = url.map(|u| Arc::new(crate::files::Client::new(&u, "tok", "").unwrap()));
        state
    }

    #[tokio::test]
    async fn no_broker_configured_is_a_noop_for_legacy_unit_tests() {
        let state = state_with_broker(None);
        quiesce_pair(&state, "tank/data", "lock").await.unwrap();
        resume(&state, "tank/data", "unlock").await;
    }

    #[tokio::test]
    async fn configured_but_broken_broker_fails_closed_with_503() {
        let mut state = state_with_broker(None);
        state.files_config_error = Some("FILES_CA_FILE is required".into());
        let (status, msg) = quiesce_pair(&state, "tank/data", "lock").await.unwrap_err();
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(msg.contains("misconfigured"), "{msg}");
    }

    #[tokio::test]
    async fn unreachable_broker_fails_closed_with_503() {
        let state = state_with_broker(Some("http://127.0.0.1:1".into()));
        let (status, msg) = quiesce_pair(&state, "tank/data", "rollback")
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(msg.contains("quiesce"), "{msg}");
        assert!(msg.contains("tank/data"), "{msg}");
    }

    #[tokio::test]
    async fn broker_quiesce_is_called_before_the_operation() {
        use axum::routing::post;
        use axum::{Json, Router};
        let app = Router::new().route(
            "/api/v1/quiesce",
            post(|| async {
                Json(serde_json::json!({
                    "status": "quiesced", "dataset": "tank/data",
                    "operation": "destroy", "jobsStopped": 1,
                    "workersEnded": 2, "filesClosed": 2
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let state = state_with_broker(Some(format!("http://{addr}")));
        quiesce_pair(&state, "tank/data", "destroy").await.unwrap();
    }
}
