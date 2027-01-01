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
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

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
    /// One async mutex per uid, so a burst of concurrent attempts for the same
    /// uid is serialised across the whole check/bind/record sequence. Without
    /// it, N requests all pass the ban check before any failure is recorded.
    locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

#[derive(Default)]
struct Entry {
    failures: VecDeque<Instant>,
    banned_until: Option<Instant>,
}

/// A held per-uid attempt lock. Dropping it releases the mutex and then prunes
/// the uid's `locks` entry once nobody else can still be queued for it, so the
/// map cannot grow with every username the process has ever seen.
pub struct Attempt<'a> {
    guard: Option<OwnedMutexGuard<()>>,
    owner: &'a Guard,
    uid: String,
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        // Release the mutex first: only then can `strong_count` be 1 for the
        // map's own reference (a waiter or holder keeps its own `Arc`).
        drop(self.guard.take());
        self.owner.prune(&self.uid);
    }
}

impl Guard {
    /// Serialise attempts for one uid. The returned guard is held across the
    /// ban check, the LDAP bind and the failure/success record, so the check
    /// and the attempt it guards are atomic with respect to each other
    /// (FR-IDN-20). The entry is pruned on drop when it is safe to do so.
    pub async fn lock(&self, uid: &str) -> Attempt<'_> {
        let lock = {
            let mut locks = self.locks.lock().unwrap();
            locks
                .entry(uid.to_string())
                .or_insert_with(|| Arc::new(AsyncMutex::new(())))
                .clone()
        };
        let guard = lock.lock_owned().await;
        Attempt {
            guard: Some(guard),
            owner: self,
            uid: uid.to_string(),
        }
    }

    /// Forget a uid's lock mutex once no attempt holds or awaits it and the
    /// regulation window has nothing recent for it, so the map stays bounded.
    /// The `strong_count` check runs under the `locks` map lock, so a
    /// concurrent `lock()` either clones this `Arc` first (count > 1, no
    /// eviction) or creates a fresh mutex after eviction with no attempt left
    /// to race against. The regulation state lives in `inner`, separate from
    /// the mutex, so an evicted mutex never loses a ban.
    fn prune(&self, uid: &str) {
        let now = Instant::now();
        let has_recent = {
            let mut inner = self.inner.lock().unwrap();
            if let Some(entry) = inner.get_mut(uid) {
                if entry.banned_until.is_some_and(|until| until > now) {
                    true
                } else {
                    entry
                        .failures
                        .retain(|at| now.duration_since(*at) < FIND_TIME);
                    !entry.failures.is_empty()
                }
            } else {
                false
            }
        };
        if has_recent {
            return;
        }
        let mut locks = self.locks.lock().unwrap();
        if locks
            .get(uid)
            .is_some_and(|lock| Arc::strong_count(lock) == 1)
        {
            locks.remove(uid);
        }
    }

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

/// Build the error returned when the SMB mirror failed after LDAP accepted
/// the new password, naming whether the best-effort LDAP rollback succeeded.
fn smb_sync_failure_message(sync_error: String, rollback: Result<(), String>) -> String {
    match rollback {
        Ok(()) => format!(
            "{sync_error}; the LDAP password was rolled back to the previous password"
        ),
        Err(rollback_error) => format!(
            "{sync_error}; rolling the LDAP password back to the previous password also failed: {rollback_error}"
        ),
    }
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

    // Read and validate the request body BEFORE taking the per-uid lock so a
    // slow client cannot hold the lock (and block its own retries) while the
    // body is still streaming in.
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

    // Hold this uid's lock across the ban check, the bind and the record so a
    // parallel burst cannot pass the check before an earlier failure lands.
    let _attempt = state.account_guard.lock(&uid).await;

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

    let Some(client) = state.identity.clone() else {
        return json(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({ "error": "Identity/LDAP is not configured" }),
        );
    };

    match client.verify_password(&uid, &body.current_password).await {
        Ok(()) => {}
        Err(crate::identity::VerifyError::Unavailable(e)) => {
            // The check could not run: answer 503, do not count it against the
            // regulation window, and record it as an error (the audit
            // middleware maps the 5xx outcome to `failed`/`server_error`).
            tracing::error!("password verification for {uid} could not run: {e}");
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
        // LDAP already holds the new password, but the SMB mirror failed. Roll
        // the LDAP password back best-effort so the user is not left with
        // split credentials, and report whether the rollback succeeded.
        let rollback = client
            .set_password(&uid, &body.current_password)
            .await
            .map(|_| ());
        let message = smb_sync_failure_message(e, rollback);
        return json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": message }),
        );
    }
    state.account_guard.record_success(&uid);
    json(
        StatusCode::OK,
        serde_json::json!({ "status": "password updated" }),
    )
}

/// The preference response: the effective mode, whether it came from an
/// explicit personal choice, and the node default it falls back to. Requires
/// the node settings store to have loaded: a corrupt/newer document must
/// answer 500 like `/api/setup/state`, never invent an Easy default.
fn preferences_document(state: &AppState, uid: &str) -> Result<serde_json::Value, String> {
    state.node_settings.require_loaded()?;
    let default_mode = state.node_settings.setup().default_mode;
    let resolved = state.account_preferences.resolved(uid, default_mode);
    Ok(serde_json::json!({
        "mode": resolved.mode,
        "defaultMode": default_mode,
        "explicit": resolved.explicit,
    }))
}

/// The caller's normalized uid from the trusted header, or the matching error
/// response. A body-supplied uid is never consulted.
fn preference_uid(req: &Request) -> Result<String, Response> {
    let Some(user) = user_from_request(req) else {
        return Err(json(
            StatusCode::UNAUTHORIZED,
            serde_json::json!({ "error": "unauthorized" }),
        ));
    };
    let uid = crate::identity::normalize_uid(&user.username);
    if let Err(e) = crate::identity::validate_identity_name("username", &uid) {
        return Err(bad_request(&e));
    }
    Ok(uid)
}

/// `GET /api/account/preferences` — the caller's effective interface mode.
pub async fn account_preferences_get(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let uid = match preference_uid(&req) {
        Ok(uid) => uid,
        Err(response) => return response,
    };
    match preferences_document(&state, &uid) {
        Ok(document) => json(StatusCode::OK, document),
        Err(e) => json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        ),
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PreferencesBody {
    /// Required: `"easy"`, `"advanced"`, `"default"` or `null` (the latter two
    /// clear the personal preference and fall back to `setup.defaultMode`).
    /// No `#[serde(default)]`: a body without `mode` is a 400, not a clear.
    mode: serde_json::Value,
}

/// `PUT /api/account/preferences` — set or clear the caller's own mode.
pub async fn account_preferences_put(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let uid = match preference_uid(&req) {
        Ok(uid) => uid,
        Err(response) => return response,
    };
    if let Err(e) = state.node_settings.require_loaded() {
        return json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        );
    }
    if let Err(e) = state.account_preferences.require_loaded() {
        return json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        );
    }
    let body: PreferencesBody = match super::zfs::read_json(req.into_body()).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let mode = match body.mode {
        serde_json::Value::Null => None,
        serde_json::Value::String(value) => match value.trim().to_ascii_lowercase().as_str() {
            "easy" => Some(crate::node_settings::InterfaceMode::Easy),
            "advanced" => Some(crate::node_settings::InterfaceMode::Advanced),
            "default" => None,
            _ => {
                return bad_request("mode must be \"easy\", \"advanced\", \"default\" or null");
            }
        },
        _ => {
            return bad_request("mode must be \"easy\", \"advanced\", \"default\" or null");
        }
    };
    if let Err(e) = state.account_preferences.set(&uid, mode) {
        return json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        );
    }
    match preferences_document(&state, &uid) {
        Ok(document) => json(StatusCode::OK, document),
        Err(e) => json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        ),
    }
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_parallel_burst_cannot_exceed_max_retries_binds() {
        // Mirrors the handler's critical section: lock the uid, check the ban,
        // then only a non-banned attempt runs a "bind" and records a failure.
        // Without the per-uid lock every task would pass `retry_after` before
        // any failure landed, yielding N binds despite MAX_RETRIES = 3.
        let guard = Arc::new(Guard::default());
        let binds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut tasks = Vec::new();
        for _ in 0..16 {
            let guard = guard.clone();
            let binds = binds.clone();
            tasks.push(tokio::spawn(async move {
                let _attempt = guard.lock("alice").await;
                if guard.retry_after("alice").is_some() {
                    return;
                }
                // A real bind is an await point; yield so a broken guard lets
                // the other tasks race past the check here.
                tokio::task::yield_now().await;
                binds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                guard.record_failure("alice");
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        assert!(
            binds.load(std::sync::atomic::Ordering::SeqCst) <= MAX_RETRIES,
            "a parallel burst must not get more than {MAX_RETRIES} guesses"
        );
        assert!(
            guard.retry_after("alice").is_some(),
            "the burst bans the uid"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_lock_map_shrinks_back_after_attempts_finish() {
        let guard = Guard::default();
        for uid in ["alice", "bob", "carol"] {
            let attempt = guard.lock(uid).await;
            assert_eq!(
                guard.locks.lock().unwrap().len(),
                1,
                "the attempt's uid has a lock while it runs"
            );
            drop(attempt);
            assert!(
                guard.locks.lock().unwrap().is_empty(),
                "the lock entry for {uid} is pruned once the attempt ends"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_pruned_lock_cannot_let_two_later_attempts_run_together() {
        // A burst that arrives while others are still queued must share one
        // mutex; pruning must never hand a fresh mutex to an overlapping
        // attempt. Count the peak concurrency inside the guarded section.
        let guard = Arc::new(Guard::default());
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peak = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let guard = guard.clone();
            let active = active.clone();
            let peak = peak.clone();
            tasks.push(tokio::spawn(async move {
                let _attempt = guard.lock("alice").await;
                let now = active.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                peak.fetch_max(now, std::sync::atomic::Ordering::SeqCst);
                tokio::task::yield_now().await;
                active.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                guard.record_success("alice");
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(
            peak.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "attempts for one uid must never overlap, even as entries are pruned"
        );
        assert!(
            guard.locks.lock().unwrap().is_empty(),
            "every lock entry is pruned after the burst"
        );
    }

    #[test]
    fn smb_sync_failure_reports_whether_the_ldap_rollback_succeeded() {
        let rolled_back =
            smb_sync_failure_message("pushing the SMB account failed".to_string(), Ok(()));
        assert!(rolled_back.contains("pushing the SMB account failed"));
        assert!(rolled_back.contains("rolled back"), "{rolled_back}");

        let failed_rollback = smb_sync_failure_message(
            "pushing the SMB account failed".to_string(),
            Err("ldap down".to_string()),
        );
        assert!(failed_rollback.contains("also failed"), "{failed_rollback}");
        assert!(failed_rollback.contains("ldap down"), "{failed_rollback}");
    }

    #[tokio::test]
    async fn password_body_is_read_before_the_per_uid_lock_is_taken() {
        use crate::auth::UserInfo;
        use axum::body::{Body, Bytes};
        use axum::extract::Request as AxumRequest;
        use std::time::Duration;
        let state = Arc::new(AppState::for_test("test-secret"));
        let (body_tx, body_rx) = tokio::sync::oneshot::channel::<Bytes>();
        let (polled_tx, polled_rx) = tokio::sync::oneshot::channel::<()>();
        let stream = futures::stream::once(async move {
            let _ = polled_tx.send(());
            body_rx
                .await
                .map_err(|_| std::io::Error::other("body dropped"))
        });
        let mut req = AxumRequest::builder()
            .method("PUT")
            .uri("/api/account/password")
            .body(Body::from_stream(stream))
            .unwrap();
        req.extensions_mut().insert(Arc::new(UserInfo {
            username: "alice".into(),
            groups: vec!["naslos_users".into()],
            email: String::new(),
            display_name: "Alice".into(),
        }));
        let handle = tokio::spawn(account_password_put(State(state.clone()), req));
        tokio::time::timeout(Duration::from_secs(2), polled_rx)
            .await
            .expect("the handler starts reading the body")
            .expect("poll signal");
        // The body has not arrived yet: if the handler held the uid lock while
        // reading it, this acquisition would time out.
        let guard = tokio::time::timeout(
            Duration::from_millis(200),
            state.account_guard.lock("alice"),
        )
        .await
        .expect("the per-uid lock must not be held while the body is read");
        drop(guard);
        let _ = body_tx.send(Bytes::from_static(
            br#"{"currentPassword":"OldPass1","newPassword":"NewPass1"}"#,
        ));
        let response = tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("handler finishes")
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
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
