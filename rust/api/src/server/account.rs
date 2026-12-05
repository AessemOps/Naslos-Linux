//! Self-service account handlers (FR-IDN-19/20): the caller changes only their
//! own password, using the uid from the trusted `Remote-User` header. The body
//! never carries a uid, so a caller cannot target another account.
//!
//! The current password is verified with an LDAP bind as the user before the
//! write. Failures feed a per-uid regulation window (the same shape as
//! Authelia's `regulation`: 3 failures in 2 minutes bans for 5 minutes) and
//! every attempt is recorded by the normal audit middleware because the route
//! is an unsafe `PUT`.

use crate::auth::user_from_request;
use crate::json;
use crate::state::AppState;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode};
use axum::response::Response;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Authelia-style regulation: this many failures inside [`FIND_TIME`] ban the
/// uid for [`BAN_TIME`].
pub const MAX_RETRIES: usize = 3;
pub const FIND_TIME: Duration = Duration::from_secs(2 * 60);
pub const BAN_TIME: Duration = Duration::from_secs(5 * 60);

/// Per-uid password-change failure tracking. In memory only, like Authelia's
/// regulation: a restart resets the counters, and the audit log keeps the
/// durable record of every attempt.
#[derive(Default)]
pub struct Guard {
    inner: Mutex<HashMap<String, Entry>>,
}

#[derive(Default)]
struct Entry {
    failures: VecDeque<Instant>,
    banned_until: Option<Instant>,
}

impl Guard {
    /// How long the uid is still banned, if at all.
    pub fn retry_after(&self, uid: &str) -> Option<Duration> {
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap();
        let entry = inner.get_mut(uid)?;
        if let Some(until) = entry.banned_until {
            if until > now {
                return Some(until - now);
            }
            entry.banned_until = None;
            entry.failures.clear();
        }
        entry
            .failures
            .retain(|at| now.duration_since(*at) < FIND_TIME);
        if entry.failures.is_empty() {
            inner.remove(uid);
        }
        None
    }

    pub fn record_failure(&self, uid: &str) {
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap();
        let entry = inner.entry(uid.to_string()).or_default();
        entry.failures.push_back(now);
        entry
            .failures
            .retain(|at| now.duration_since(*at) < FIND_TIME);
        if entry.failures.len() >= MAX_RETRIES {
            entry.banned_until = Some(now + BAN_TIME);
            entry.failures.clear();
        }
    }

    pub fn record_success(&self, uid: &str) {
        self.inner.lock().unwrap().remove(uid);
    }
}

fn bad_request(msg: &str) -> Response {
    json(StatusCode::BAD_REQUEST, serde_json::json!({ "error": msg }))
}

/// Reject a new password that Authelia's `password_policy.standard` (chart
/// value: 8-72 chars, upper, lower, number) would refuse at sign-in. Without
/// this a user could "change" their password to one the portal rejects and
/// lock themselves out.
fn validate_new_password(password: &str) -> Result<(), &'static str> {
    if password.chars().count() < 8 {
        return Err("new password must be at least 8 characters");
    }
    if password.chars().count() > 72 {
        return Err("new password must be at most 72 characters");
    }
    if !password.chars().any(|c| c.is_ascii_uppercase()) {
        return Err("new password must contain an uppercase letter");
    }
    if !password.chars().any(|c| c.is_ascii_lowercase()) {
        return Err("new password must contain a lowercase letter");
    }
    if !password.chars().any(|c| c.is_ascii_digit()) {
        return Err("new password must contain a number");
    }
    Ok(())
}

#[derive(Default, serde::Deserialize)]
struct PasswordChangeBody {
    #[serde(default, rename = "currentPassword")]
    current_password: String,
    #[serde(default, rename = "newPassword")]
    new_password: String,
}

/// `PUT /api/account/password` — change the caller's own password.
pub async fn account_password_put(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let Some(user) = user_from_request(&req) else {
        return json(
            StatusCode::UNAUTHORIZED,
            serde_json::json!({ "error": "unauthorized" }),
        );
    };
    // The uid comes only from the trusted proxy header, never from the body.
    let uid = crate::identity::normalize_uid(&user.username);
    if let Err(e) = crate::identity::validate_identity_name("username", &uid) {
        return bad_request(&e);
    }

    if let Some(wait) = state.account_guard.retry_after(&uid) {
        let seconds = wait.as_secs().max(1);
        let mut response = json(
            StatusCode::TOO_MANY_REQUESTS,
            serde_json::json!({
                "error": format!("too many failed attempts; retry in {seconds} seconds")
            }),
        );
        if let Ok(value) = HeaderValue::from_str(&seconds.to_string()) {
            response.headers_mut().insert("retry-after", value);
        }
        return response;
    }

    let body: PasswordChangeBody = match super::zfs::read_json(req.into_body()).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    if body.current_password.is_empty() {
        return bad_request("current password is required");
    }
    if body.new_password.is_empty() {
        return bad_request("new password is required");
    }
    // Check the policy before the bind: a weak new password must not consume a
    // current-password attempt against the regulation window.
    if let Err(message) = validate_new_password(&body.new_password) {
        return bad_request(message);
    }

    let Some(client) = state.identity.clone() else {
        return json(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({ "error": "Identity/LDAP is not configured" }),
        );
    };

    match client.verify_password(&uid, &body.current_password).await {
        Ok(()) => {}
        Err(crate::identity::VerifyError::Unavailable(e)) => {
            tracing::warn!("password verification for {uid} could not run: {e}");
            return json(
                StatusCode::SERVICE_UNAVAILABLE,
                serde_json::json!({ "error": "Identity/LDAP is unavailable" }),
            );
        }
        Err(crate::identity::VerifyError::Invalid) => {
            state.account_guard.record_failure(&uid);
            return json(
                StatusCode::BAD_REQUEST,
                serde_json::json!({ "error": "current password is incorrect" }),
            );
        }
    }

    let nt_hash = match client.set_password(&uid, &body.new_password).await {
        Ok(hash) => hash,
        Err(e) => {
            return json(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({ "error": e }),
            );
        }
    };
    if let Err(e) = super::users::sync_smb_password(&state, &uid, &nt_hash).await {
        return json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        );
    }
    state.account_guard.record_success(&uid);
    json(
        StatusCode::OK,
        serde_json::json!({ "status": "password updated" }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_failures_ban_and_a_success_clears() {
        let guard = Guard::default();
        assert!(guard.retry_after("alice").is_none());
        guard.record_failure("alice");
        guard.record_failure("alice");
        assert!(
            guard.retry_after("alice").is_none(),
            "two failures stay below the threshold"
        );
        guard.record_failure("alice");
        let wait = guard
            .retry_after("alice")
            .expect("the third failure bans the uid");
        assert!(
            wait <= BAN_TIME,
            "the ban must not exceed the configured window"
        );
        assert!(
            guard.retry_after("bob").is_none(),
            "another uid is unaffected"
        );

        guard.record_success("alice");
        assert!(guard.retry_after("alice").is_none());
    }

    #[test]
    fn the_new_password_mirrors_the_authelia_policy() {
        assert!(validate_new_password("GoodPass1").is_ok());
        assert!(validate_new_password("short1A").is_err());
        assert!(validate_new_password("alllowercase1").is_err());
        assert!(validate_new_password("ALLUPPERCASE1").is_err());
        assert!(validate_new_password("NoNumbersHere").is_err());
        assert!(validate_new_password(&"A1".repeat(37)).is_err(), "74 > 72");
    }

    #[test]
    fn the_body_cannot_name_a_target_uid() {
        // The deserializer has no uid field, so a caller-supplied uid is
        // silently ignored; the handler only ever reads `Remote-User`.
        let body: PasswordChangeBody = serde_json::from_str(
            r#"{"uid":"someone-else","currentPassword":"old","newPassword":"new"}"#,
        )
        .unwrap();
        assert_eq!(body.current_password, "old");
        assert_eq!(body.new_password, "new");
    }

    #[test]
    fn failures_outside_the_window_do_not_accumulate() {
        // Shrink the window for the test by injecting old timestamps.
        let guard = Guard::default();
        {
            let mut inner = guard.inner.lock().unwrap();
            let entry = inner.entry("carol".to_string()).or_default();
            entry
                .failures
                .push_back(Instant::now() - FIND_TIME - Duration::from_secs(1));
            entry
                .failures
                .push_back(Instant::now() - FIND_TIME - Duration::from_secs(1));
        }
        guard.record_failure("carol");
        assert!(
            guard.retry_after("carol").is_none(),
            "old failures must be pruned before counting the new one"
        );
    }
}
