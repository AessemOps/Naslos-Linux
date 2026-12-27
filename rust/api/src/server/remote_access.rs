//! NetBird remote-access HTTP handlers (FR-NB, package N2).
//!
//! Admin-only through the owner router and audited by the audit middleware.
//! The setup key in the PUT body is never echoed back, logged or recorded in
//! the audit log; only the secret-free [`StatusView`](crate::remote_access::StatusView)
//! is returned.

use axum::body::Body;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use std::sync::Arc;

use crate::json;
use crate::remote_access::{ApiError, PutRequest};
use crate::state::AppState;

fn error_response(error: ApiError) -> Response {
    let status = StatusCode::from_u16(error.status).unwrap_or(StatusCode::BAD_REQUEST);
    json(status, serde_json::json!({ "error": error.message }))
}

fn status_response(result: Result<crate::remote_access::StatusView, ApiError>) -> Response {
    match result {
        Ok(view) => json(
            StatusCode::OK,
            serde_json::to_value(view).unwrap_or_else(|_| serde_json::json!({})),
        ),
        Err(error) => error_response(error),
    }
}

/// `GET /api/remote-access/netbird`
pub async fn netbird_get(State(state): State<Arc<AppState>>) -> Response {
    status_response(crate::remote_access::status(&state).await)
}

/// `PUT /api/remote-access/netbird`
pub async fn netbird_put(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let request: PutRequest = match super::zfs::read_json(body).await {
        Ok(request) => request,
        Err(response) => return response,
    };
    status_response(crate::remote_access::put(&state, request).await)
}

/// `DELETE /api/remote-access/netbird`
pub async fn netbird_delete(State(state): State<Arc<AppState>>) -> Response {
    status_response(crate::remote_access::delete(&state).await)
}
