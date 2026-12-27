//! JSON response helpers and error → status mapping (mirrors the Go handlers).

use crate::zfs::validation::ZfsError;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Serialize;

/// A JSON control request is tiny; the `zfs receive` stream is the only large
/// body and gets a high but finite cap.
pub const MAX_JSON_BODY_BYTES: usize = 1 << 20; // 1 MiB
pub const MAX_STREAM_BODY_BYTES: u64 = 1 << 40; // 1 TiB

/// Serialize like Go's `json.NewEncoder.Encode`: JSON plus a trailing newline.
pub fn json_response<T: Serialize>(status: StatusCode, value: &T) -> Response {
    let mut body = serde_json::to_vec(value).unwrap_or_default();
    body.push(b'\n');
    (status, [(header::CONTENT_TYPE, "application/json")], body).into_response()
}

/// `{"error": "..."}` with the given status.
pub fn write_error(status: StatusCode, msg: impl Into<String>) -> Response {
    json_response(status, &serde_json::json!({ "error": msg.into() }))
}

/// Caller-fixable input is 400, a live consumer is 409; anything else is a 500
/// (NAS-003). A 409 names the consumer/share/job so the operator can stop it.
///
/// A 500's message can contain host paths, device names and zfs stderr, which
/// the browser does not need. Log it with a reference id and return that id.
pub fn write_client_error(err: &ZfsError) -> Response {
    if err.is_validation() {
        return write_error(StatusCode::BAD_REQUEST, err.to_string());
    }
    if err.is_conflict() {
        return write_error(StatusCode::CONFLICT, err.to_string());
    }
    let reference = error_reference();
    tracing::error!(reference, error = %err, "agent command failed");
    write_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("internal error (ref {reference})"),
    )
}

pub(crate) fn error_reference() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() ^ d.as_secs() as u32)
        .unwrap_or(0);
    format!("{nanos:08x}")
}

/// A single-line, bounded failure reason safe to return for a `502` strict
/// listing: control characters are collapsed, the `/host` prefix is removed
/// and the text is truncated.
pub fn sanitize_reason(err: &ZfsError) -> String {
    let cleaned: String = err
        .to_string()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed = collapsed.replace("/host/", "/");
    const MAX_CHARS: usize = 200;
    if collapsed.chars().count() > MAX_CHARS {
        collapsed = collapsed.chars().take(MAX_CHARS).collect::<String>();
        collapsed.push('…');
    }
    if collapsed.is_empty() {
        "pool status could not be read".to_string()
    } else {
        collapsed
    }
}

/// Read a JSON body with a cap, mapping any failure to a 400 (the Go decoder
/// returned 400 for every decode error).
// The Err variant is an axum `Response` (>128 bytes); boxing it would ripple
// through every handler for no real benefit here.
#[allow(clippy::result_large_err)]
pub async fn read_json<T: serde::de::DeserializeOwned>(
    body: axum::body::Body,
    limit: usize,
) -> Result<T, Response> {
    let bytes = axum::body::to_bytes(body, limit)
        .await
        .map_err(|e| write_error(StatusCode::BAD_REQUEST, e.to_string()))?;
    serde_json::from_slice(&bytes).map_err(|e| write_error(StatusCode::BAD_REQUEST, e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_reason_flattens_control_chars_and_whitespace() {
        let reason = sanitize_reason(&ZfsError::Other("a\nb\tc\r  d".to_string()));
        assert_eq!(reason, "a b c d");
    }

    #[test]
    fn sanitize_reason_strips_the_host_prefix() {
        let reason = sanitize_reason(&ZfsError::Other(
            "cannot open /host/dev/sda: /host/proc failed".to_string(),
        ));
        assert_eq!(reason, "cannot open /dev/sda: /proc failed");
    }

    #[test]
    fn sanitize_reason_truncates_long_reasons_with_an_ellipsis() {
        let reason = sanitize_reason(&ZfsError::Other("x".repeat(250)));
        assert_eq!(reason.chars().count(), 201);
        assert!(reason.ends_with('…'));
        assert!(reason.starts_with(&"x".repeat(200)));
    }

    #[test]
    fn sanitize_reason_has_an_empty_fallback() {
        assert_eq!(
            sanitize_reason(&ZfsError::Other(" \n\t ".to_string())),
            "pool status could not be read"
        );
    }
}
