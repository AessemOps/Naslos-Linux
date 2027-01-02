//! Terminal WebSocket endpoints (port of `server/websocket.go`): log streaming
//! and an interactive exec session, both over the bundled `kubectl`.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Extension, FromRequestParts, Query, Request, State};
use axum::http::{header::HOST, HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use futures::{SinkExt, StreamExt};
use tokio::io::AsyncReadExt;

use super::pods::{default_namespace, validate_kube_name};
use crate::audit::SessionAudit;
use crate::auth::UserInfo;
use crate::json;
use crate::state::AppState;

/// The shells the terminal offers, in preference order.
pub fn shell_names() -> Vec<&'static str> {
    vec!["bash", "sh", "ash", "zsh"]
}

fn shell_command(shell: &str) -> Result<Vec<&'static str>, String> {
    let name = if shell.trim().is_empty() {
        "sh".to_string()
    } else {
        shell.trim().to_lowercase()
    };
    match name.as_str() {
        "bash" => Ok(vec![
            "/usr/bin/env",
            "TERM=xterm-256color",
            "/bin/bash",
            "-l",
        ]),
        "sh" => Ok(vec!["/usr/bin/env", "TERM=xterm-256color", "/bin/sh"]),
        "ash" => Ok(vec!["/usr/bin/env", "TERM=xterm-256color", "/bin/ash"]),
        "zsh" => Ok(vec![
            "/usr/bin/env",
            "TERM=xterm-256color",
            "/bin/zsh",
            "-l",
        ]),
        _ => Err(format!(
            "unsupported shell {name:?} (supported: {})",
            shell_names().join(", ")
        )),
    }
}

pub(crate) fn kubectl_binary() -> String {
    std::env::var("KUBECTL_BIN").unwrap_or_else(|_| "kubectl".to_string())
}

pub(crate) fn kubeconfig_args() -> Vec<String> {
    match crate::helm::resolve_api_kubeconfig() {
        Some(p) => vec!["--kubeconfig".into(), p.display().to_string()],
        None => Vec::new(),
    }
}

/// Terminal session bounds. Read once from the environment:
/// `TERMINAL_MAX_SESSION_SECS` (default 8 h), `TERMINAL_IDLE_TIMEOUT_SECS`
/// (default 30 min), `TERMINAL_MAX_SESSIONS` (default 8 concurrent execs).
struct SessionLimits {
    max: std::time::Duration,
    idle: std::time::Duration,
    max_sessions: usize,
}

fn env_secs(name: &str, default: u64) -> std::time::Duration {
    let Ok(raw) = std::env::var(name) else {
        return std::time::Duration::from_secs(default);
    };
    match raw.trim().parse::<u64>() {
        Ok(n) if n > 0 => std::time::Duration::from_secs(n),
        _ => {
            tracing::warn!("{name}={raw:?} is not a positive integer; using {default}s");
            std::time::Duration::from_secs(default)
        }
    }
}

fn session_limits() -> &'static SessionLimits {
    static LIMITS: std::sync::OnceLock<SessionLimits> = std::sync::OnceLock::new();
    LIMITS.get_or_init(|| SessionLimits {
        max: env_secs("TERMINAL_MAX_SESSION_SECS", 8 * 60 * 60),
        idle: env_secs("TERMINAL_IDLE_TIMEOUT_SECS", 30 * 60),
        max_sessions: env_secs("TERMINAL_MAX_SESSIONS", 8).as_secs() as usize,
    })
}

fn exec_slots() -> &'static std::sync::Arc<tokio::sync::Semaphore> {
    static SLOTS: std::sync::OnceLock<std::sync::Arc<tokio::sync::Semaphore>> =
        std::sync::OnceLock::new();
    SLOTS.get_or_init(|| {
        std::sync::Arc::new(tokio::sync::Semaphore::new(session_limits().max_sessions))
    })
}

/// Log streams have their own session cap (A-6): each one spawns a `kubectl
/// logs -f` process, so a tab farm must be bounded like the exec sessions.
fn logs_slots() -> &'static std::sync::Arc<tokio::sync::Semaphore> {
    static SLOTS: std::sync::OnceLock<std::sync::Arc<tokio::sync::Semaphore>> =
        std::sync::OnceLock::new();
    SLOTS.get_or_init(|| {
        std::sync::Arc::new(tokio::sync::Semaphore::new(session_limits().max_sessions))
    })
}

/// Session revalidation cadence for long-lived privileged WebSockets (Terminal
/// and VNC). Defaults to 60 seconds (`WS_SESSION_REVALIDATE_SECS`).
pub(crate) fn ws_revalidate_interval() -> std::time::Duration {
    env_secs("WS_SESSION_REVALIDATE_SECS", 60)
}

/// Outcome of re-checking an active admin WebSocket session against LDAP.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SessionCheck {
    Valid,
    Revoked(&'static str),
    Unavailable(String),
}

/// Pure decision helper so disabled/demoted admin checks are unit-testable
/// without an LDAP server.
pub(crate) fn evaluate_admin_person(
    person: &crate::identity::Person,
    groups: &[String],
) -> SessionCheck {
    if !person.enabled {
        return SessionCheck::Revoked("account disabled");
    }
    if crate::rbac::role_for_groups(groups) != crate::rbac::Role::Admin {
        return SessionCheck::Revoked("admin privileges revoked");
    }
    SessionCheck::Valid
}

/// Revalidate that an active Terminal or VNC session's user is still enabled
/// and still a member of `naslos_admins` in LDAP. Fails closed (`Unavailable`)
/// when the identity client is unconfigured so active sessions are terminated
/// under the two-strike rule instead of skipping revalidation silently.
pub(crate) async fn revalidate_admin_session(state: &AppState, username: &str) -> SessionCheck {
    let uid = username.trim();
    if uid.is_empty() {
        return SessionCheck::Revoked("missing authenticated username");
    }
    let Some(identity) = state.identity.as_ref() else {
        return SessionCheck::Unavailable("identity directory is not configured".to_string());
    };
    let person = match identity.get_person(uid).await {
        Ok(p) => p,
        Err(e) => {
            if e.to_ascii_lowercase().contains("not found") {
                return SessionCheck::Revoked("account deleted");
            }
            return SessionCheck::Unavailable(e);
        }
    };
    let groups = match identity.get_person_groups(uid).await {
        Ok(g) => g,
        Err(e) => return SessionCheck::Unavailable(e),
    };
    evaluate_admin_person(&person, &groups)
}

/// The workload namespace where `naslos-terminal` runs (`NASLOS_WORKLOAD_NAMESPACE`,
/// falling back to `default_namespace()` for single-namespace installs).
fn workload_namespace() -> String {
    std::env::var("NASLOS_WORKLOAD_NAMESPACE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(default_namespace)
}

/// Check whether `pod_obj` (`pod` / `resolved_container`) in `namespace` is an
/// allowed `/api/ws/exec` target.
///
/// By default, exec is restricted to the `shell` container of
/// `naslos-terminal-*` pods carrying `app.kubernetes.io/name: naslos-terminal`
/// in the workload namespace so co-located privileged daemons (`naslos-agent`,
/// `naslos-vmd`, `naslos-files`, `naslos-samba`, `naslos-nfs`) cannot be
/// exec'd via the API. Set `TERMINAL_ALLOW_ANY_POD=1` only in local dev.
fn exec_target_allowed(
    pod_obj: &serde_json::Value,
    pod_name: &str,
    namespace: &str,
    resolved_container: &str,
    expected_namespace: &str,
    allow_any_pod: bool,
) -> Result<(), String> {
    if allow_any_pod {
        return Ok(());
    }
    if namespace != expected_namespace {
        return Err(format!(
            "terminal exec is restricted to namespace {expected_namespace:?}"
        ));
    }
    if !pod_name.starts_with("naslos-terminal-") {
        return Err(
            "terminal exec is restricted to naslos-terminal-* pods (other workloads are refused)"
                .to_string(),
        );
    }
    let app_name = pod_obj
        .pointer("/metadata/labels/app.kubernetes.io~1name")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if app_name != "naslos-terminal" {
        return Err(
            "terminal exec is restricted to the naslos-terminal pod (other workloads are refused)"
                .to_string(),
        );
    }
    if resolved_container != "shell" {
        return Err(
            "terminal exec is restricted to the 'shell' container of naslos-terminal".to_string(),
        );
    }
    Ok(())
}

fn allow_any_exec_pod() -> bool {
    matches!(
        std::env::var("TERMINAL_ALLOW_ANY_POD")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes"
    )
}

fn capture_transcript_lines() -> bool {
    matches!(
        std::env::var("TERMINAL_TRANSCRIPT_CAPTURE")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes"
    )
}

const TRANSCRIPT_MAX_COMMANDS: usize = 256;
const TRANSCRIPT_MAX_LINE_BYTES: usize = 256;
const TRANSCRIPT_MAX_TOTAL_BYTES: usize = 32 * 1024;

/// Bounded, sanitized session telemetry & optional line transcript recorder.
///
/// By default (`capture_lines = false`), only session metadata (`bytesIn`,
/// `bytesOut`, `lineCount`, `durationMs`, `reason`) is recorded so interactive
/// password prompts (`sudo`, `passwd`, `ssh`) are never persisted to the audit
/// log. Setting `TERMINAL_TRANSCRIPT_CAPTURE=1` opts into capturing redacted
/// input lines.
#[derive(Default)]
struct TranscriptRecorder {
    capture_lines: bool,
    current: String,
    commands: Vec<String>,
    line_count: u64,
    total_bytes: usize,
    bytes_in: u64,
    bytes_out: u64,
    truncated: bool,
    in_escape: bool,
}

impl TranscriptRecorder {
    fn new(capture_lines: bool) -> Self {
        Self {
            capture_lines,
            ..Default::default()
        }
    }

    fn note_output(&mut self, bytes: usize) {
        self.bytes_out = self.bytes_out.saturating_add(bytes as u64);
    }

    fn note_input(&mut self, data: &[u8]) {
        self.bytes_in = self.bytes_in.saturating_add(data.len() as u64);
        let text = String::from_utf8_lossy(data);
        for ch in text.chars() {
            if self.in_escape {
                // Consume ANSI CSI / escape sequences until their final letter.
                if ch.is_ascii_alphabetic() || ch == '~' || ch == '\x07' {
                    self.in_escape = false;
                }
                continue;
            }
            match ch {
                '\x1b' => {
                    self.in_escape = true;
                }
                '\r' | '\n' => {
                    self.flush_line();
                }
                '\x08' | '\x7f' => {
                    self.current.pop();
                }
                '\x03' | '\x04' => {
                    // Ctrl+C / Ctrl+D cancels the current line buffer.
                    self.current.clear();
                }
                c if c.is_control() => {}
                c => {
                    if self.current.len() < TRANSCRIPT_MAX_LINE_BYTES {
                        self.current.push(c);
                    }
                }
            }
        }
    }

    fn flush_line(&mut self) {
        let trimmed = self.current.trim();
        if trimmed.is_empty() {
            self.current.clear();
            return;
        }
        self.line_count = self.line_count.saturating_add(1);
        if !self.capture_lines {
            self.current.clear();
            return;
        }
        let sanitized = redact_command_secrets(trimmed);
        self.current.clear();
        if self.commands.len() >= TRANSCRIPT_MAX_COMMANDS
            || self.total_bytes.saturating_add(sanitized.len()) > TRANSCRIPT_MAX_TOTAL_BYTES
        {
            self.truncated = true;
            return;
        }
        self.total_bytes = self.total_bytes.saturating_add(sanitized.len());
        self.commands.push(sanitized);
    }

    fn finish(mut self, duration_ms: u64, actor: &str, reason: &str) -> serde_json::Value {
        self.flush_line();
        let mut summary = serde_json::json!({
            "actor": actor,
            "reason": reason,
            "durationMs": duration_ms,
            "bytesIn": self.bytes_in,
            "bytesOut": self.bytes_out,
            "lineCount": self.line_count,
        });
        if self.capture_lines {
            summary["commandCount"] = serde_json::json!(self.commands.len());
            summary["truncated"] = serde_json::json!(self.truncated);
            summary["commands"] = serde_json::json!(self.commands);
        }
        summary
    }
}

/// Mask values of common credential flags (including attached short options
/// like `-psecret` / `-wsecret`) and environment assignments so opt-in
/// transcripts avoid leaking obvious secrets.
fn redact_command_secrets(line: &str) -> String {
    let mut out = Vec::new();
    let mut mask_next = false;
    for token in line.split_whitespace() {
        if mask_next {
            out.push("[REDACTED]".to_string());
            mask_next = false;
            continue;
        }
        let lower = token.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "--password"
                | "--passwd"
                | "--pass"
                | "--token"
                | "--secret"
                | "--api-key"
                | "--apikey"
                | "-p"
                | "-w"
        ) {
            out.push(token.to_string());
            mask_next = true;
            continue;
        }
        if (token.starts_with("-p") || token.starts_with("-w")) && token.len() > 2 {
            out.push(format!("{}[REDACTED]", &token[..2]));
            continue;
        }
        if let Some((key, _val)) = token.split_once('=') {
            let k = key.to_ascii_lowercase();
            if k.contains("pass")
                || k.contains("secret")
                || k.contains("token")
                || k.contains("key")
            {
                out.push(format!("{key}=[REDACTED]"));
                continue;
            }
        }
        out.push(token.to_string());
    }
    out.join(" ")
}

/// `GET /api/ws/logs?namespace&pod&container`
pub async fn logs_ws(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if let Some(response) = audit_degraded(&state) {
        return response;
    }
    if !origin_allowed(&headers, &[]) {
        return json(
            StatusCode::FORBIDDEN,
            serde_json::json!({ "error": "websocket origin refused" }),
        );
    }
    let namespace = query
        .get("namespace")
        .cloned()
        .unwrap_or_else(default_namespace);
    let pod = query.get("pod").cloned().unwrap_or_default();
    let container = query.get("container").cloned().unwrap_or_default();
    if pod.is_empty() {
        return json(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": "pod parameter required" }),
        );
    }
    if let Err(e) = validate_kube_name(&namespace, "namespace") {
        return json(StatusCode::BAD_REQUEST, serde_json::json!({ "error": e }));
    }
    if let Err(e) = validate_kube_name(&pod, "pod") {
        return json(StatusCode::BAD_REQUEST, serde_json::json!({ "error": e }));
    }

    // Acquire the session slot before the durable begin record, so a refused
    // attach never leaves an orphan begin.
    let permit = match logs_slots().clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            return json(
                StatusCode::TOO_MANY_REQUESTS,
                serde_json::json!({ "error": "too many log streams; close one and retry" }),
            )
        }
    };
    let target = format!("{namespace}/{pod}/{container}");
    let pending = crate::audit::Pending::session(
        &user,
        "logs",
        &axum::http::Method::GET,
        "/api/ws/logs",
        &target,
    );
    let audit = match SessionAudit::begin(&state, pending).await {
        Ok(audit) => audit,
        Err(_) => return audit_refused(),
    };
    ws.max_message_size(4 << 20)
        .max_frame_size(1 << 20)
        .on_upgrade(move |socket| async move {
            logs_stream(socket, namespace, pod, container, permit).await;
            audit.finish(&state, 101).await;
        })
}

async fn logs_stream(
    socket: WebSocket,
    namespace: String,
    pod: String,
    container: String,
    _slot: tokio::sync::OwnedSemaphorePermit,
) {
    let (mut sender, mut receiver) = socket.split();
    let mut args = kubeconfig_args();
    args.extend([
        "logs".into(),
        "-f".into(),
        pod.clone(),
        "-n".into(),
        namespace.clone(),
        "--tail=200".into(),
    ]);
    if !container.is_empty() {
        args.push("-c".into());
        args.push(container.clone());
    }
    let mut logs_cmd = tokio::process::Command::new(kubectl_binary());
    crate::proc::scrub(&mut logs_cmd);
    let mut child = match logs_cmd
        .kill_on_drop(true)
        .args(&args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            let _ = sender
                .send(Message::Text(
                    format!("\r\n\x1b[31mCannot stream logs: {e}\x1b[0m\r\n").into(),
                ))
                .await;
            return;
        }
    };
    let mut stdout = child.stdout.take().expect("stdout piped");
    let mut stderr = child.stderr.take().expect("stderr piped");

    let send_task = {
        let mut sender = sender;
        tokio::spawn(async move {
            let mut out_buf = [0u8; 4096];
            let mut err_buf = [0u8; 4096];
            loop {
                tokio::select! {
                    r = stdout.read(&mut out_buf) => match r {
                        Ok(0) => break,
                        Ok(n) => {
                            if sender.send(Message::Text(String::from_utf8_lossy(&out_buf[..n]).into_owned().into())).await.is_err() {
                                break;
                            }
                        }
                        Err(e) => {
                            let _ = sender.send(Message::Text(format!("\r\n\x1b[31mError reading logs: {e}\x1b[0m\r\n").into())).await;
                            break;
                        }
                    },
                    r = stderr.read(&mut err_buf) => {
                        if let Ok(n) = r {
                            if n > 0 {
                                let _ = sender.send(Message::Text(String::from_utf8_lossy(&err_buf[..n]).into_owned().into())).await;
                            }
                        }
                    }
                }
            }
            let _ = sender
                .send(Message::Text(
                    "\r\n\x1b[33m--- log stream ended ---\x1b[0m\r\n".into(),
                ))
                .await;
            let _ = sender.close().await;
        })
    };

    // Drain incoming frames (the logs client sends none) so the socket closes
    // cleanly; when it does, stop the process. The stream is also bounded so a
    // forgotten tab cannot follow logs forever.
    let deadline = tokio::time::Instant::now() + session_limits().max;
    loop {
        let next = tokio::select! {
            _ = tokio::time::sleep_until(deadline) => {
                tracing::info!("logs websocket hit the maximum session duration");
                None
            }
            msg = receiver.next() => msg,
        };
        match next {
            None => break,
            Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
            Some(Ok(_)) => {}
        }
    }
    let _ = child.kill().await;
    send_task.abort();
    let _ = send_task.await;
}

/// `GET /api/ws/exec?namespace&pod&container&shell`
pub async fn exec_ws(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
    request: Request,
) -> Response {
    let user = request
        .extensions()
        .get::<Arc<UserInfo>>()
        .cloned()
        .unwrap_or_else(|| {
            Arc::new(UserInfo {
                username: String::new(),
                groups: Vec::new(),
                email: String::new(),
                display_name: String::new(),
            })
        });
    if !origin_allowed(request.headers(), &[]) {
        return json(
            StatusCode::FORBIDDEN,
            serde_json::json!({ "error": "websocket origin refused" }),
        );
    }
    let namespace = query
        .get("namespace")
        .cloned()
        .unwrap_or_else(default_namespace);
    let pod = query.get("pod").cloned().unwrap_or_default();
    let container = query.get("container").cloned().unwrap_or_default();
    let shell = query.get("shell").cloned().unwrap_or_default();
    if pod.is_empty() {
        return json(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": "pod parameter required" }),
        );
    }
    if let Err(e) = validate_kube_name(&namespace, "namespace") {
        return json(StatusCode::BAD_REQUEST, serde_json::json!({ "error": e }));
    }
    if let Err(e) = validate_kube_name(&pod, "pod") {
        return json(StatusCode::BAD_REQUEST, serde_json::json!({ "error": e }));
    }
    let command = match shell_command(&shell) {
        Ok(c) => c,
        Err(e) => return json(StatusCode::BAD_REQUEST, serde_json::json!({ "error": e })),
    };
    let Some(kube) = state.kube.clone() else {
        return json(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({ "error": "cannot reach the Kubernetes API: no client configured" }),
        );
    };

    // Resolve the pod and container before upgrading, so a bad target is an HTTP
    // status the UI can show rather than text inside a terminal.
    let pod_obj = match kube.get_json("pod", &pod, &namespace).await {
        Ok(Some(v)) => v,
        _ => {
            return json(
                StatusCode::NOT_FOUND,
                serde_json::json!({ "error": format!("cannot find pod {namespace}/{pod}") }),
            )
        }
    };
    let resolved = match resolve_container(&pod_obj, &container) {
        Ok(c) => c,
        Err(e) => return json(StatusCode::BAD_REQUEST, serde_json::json!({ "error": e })),
    };
    if let Err(e) = exec_target_allowed(
        &pod_obj,
        &pod,
        &namespace,
        &resolved,
        &workload_namespace(),
        allow_any_exec_pod(),
    ) {
        return json(StatusCode::FORBIDDEN, serde_json::json!({ "error": e }));
    }
    let phase = pod_obj
        .get("status")
        .and_then(|s| s.get("phase"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if phase != "Running" {
        return json(
            StatusCode::CONFLICT,
            serde_json::json!({ "error": format!("pod {pod} is {phase}, not running") }),
        );
    }

    let is_ws = request
        .headers()
        .get(axum::http::header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false);
    if !is_ws {
        let shell_name = if shell.trim().is_empty() {
            "sh".to_string()
        } else {
            shell.trim().to_lowercase()
        };
        return json(
            StatusCode::OK,
            serde_json::json!({
                "namespace": namespace, "pod": pod, "container": resolved,
                "shell": shell_name, "status": "ready to attach",
            }),
        );
    }

    let (mut parts, _body) = request.into_parts();
    let ws = match WebSocketUpgrade::from_request_parts(&mut parts, &state).await {
        Ok(ws) => ws,
        Err(e) => return e.into_response(),
    };
    // The audit log is the precondition for opening an interactive session:
    // refuse the upgrade when it is degraded (R-027-core).
    if let Some(response) = audit_degraded(&state) {
        return response;
    }
    // Take the session slot first: a 429 must not leave an orphan begin
    // record behind (A-7).
    let permit = match exec_slots().clone().try_acquire_owned() {
        Ok(p) => p,
        Err(_) => {
            return json(
                StatusCode::TOO_MANY_REQUESTS,
                serde_json::json!({ "error": "too many terminal sessions; close one and retry" }),
            )
        }
    };
    let target = format!("{namespace}/{pod}/{resolved}");
    let pending = crate::audit::Pending::session(
        &user,
        "terminal",
        &axum::http::Method::GET,
        "/api/ws/exec",
        &target,
    );
    let audit = match SessionAudit::begin(&state, pending).await {
        Ok(audit) => audit,
        Err(_) => return audit_refused(),
    };

    let username = user.username.clone();
    let target_for_audit = target.clone();
    ws.max_message_size(1 << 20)
        .max_frame_size(256 << 10)
        .on_upgrade(move |socket| async move {
            let summary = exec_session(
                socket,
                state.clone(),
                username,
                namespace,
                pod,
                resolved,
                command,
                permit,
            )
            .await;
            let transcript_pending = crate::audit::Pending::system(
                "terminal",
                "terminal.transcript",
                Some(target_for_audit),
                summary,
            );
            if let Ok(done) = state.audit.begin_async(transcript_pending).await {
                let _ = state.audit.finish_async(&done, 200).await;
            }
            audit.finish(&state, 101).await;
        })
}

/// The 503 shape for a degraded audit log: a session that cannot be recorded
/// is never opened.
fn audit_degraded(state: &Arc<AppState>) -> Option<Response> {
    state.audit.status().ne("ok").then(|| {
        json(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({ "error": "audit unavailable: sessions are refused until the audit log is repaired" }),
        )
    })
}

fn audit_refused() -> Response {
    json(
        StatusCode::SERVICE_UNAVAILABLE,
        serde_json::json!({ "error": "audit unavailable: the session could not be recorded" }),
    )
}

/// Same-host WebSocket origin check (port of the Go `CheckOrigin`, NAS-009;
/// tightened by R-028a).
///
/// Browsers always send `Origin` on a WebSocket handshake; non-browser clients
/// (CLI, tests) do not. A present `Origin` must be `https` and its authority
/// must be **exactly** the request `Host` (including the port). SSO domains
/// are not an expansion: an SSO page that wants the terminal must be served
/// from the same authority. `http` is refused so a downgraded origin cannot
/// borrow the session.
pub(crate) fn origin_allowed(headers: &HeaderMap, _extra_hosts: &[String]) -> bool {
    let Some(origin) = headers
        .get(axum::http::header::ORIGIN)
        .and_then(|v| v.to_str().ok())
    else {
        return true;
    };
    let uri: Uri = match origin.parse() {
        Ok(uri) => uri,
        Err(_) => return false,
    };
    if uri.scheme_str() != Some("https") {
        return false;
    }
    // Reject an origin that carries a path/query: an Origin header is an
    // origin, not a URL.
    if uri.path_and_query().is_some_and(|pq| pq.as_str() != "/") {
        return false;
    }
    let Some(authority) = uri.authority().map(|a| a.to_string()) else {
        return false;
    };
    // `Host`, never `X-Forwarded-Host`: a hop that forwards the client value
    // would otherwise let `Origin: https://evil` + `X-Forwarded-Host: evil`
    // pass this check. Traefik preserves the real Host.
    headers
        .get(HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .is_some_and(|host| !host.is_empty() && authority.eq_ignore_ascii_case(host))
}

fn resolve_container(pod: &serde_json::Value, requested: &str) -> Result<String, String> {
    let names: Vec<String> = pod
        .get("spec")
        .and_then(|s| s.get("containers"))
        .and_then(|c| c.as_array())
        .map(|cs| {
            cs.iter()
                .filter_map(|c| c.get("name").and_then(|n| n.as_str()))
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default();
    if !requested.is_empty() {
        if names.iter().any(|n| n == requested) {
            return Ok(requested.to_string());
        }
        return Err(format!(
            "pod has no container {requested:?} (containers: {})",
            names.join(", ")
        ));
    }
    match names.len() {
        0 => Err("pod has no containers".to_string()),
        1 => Ok(names[0].clone()),
        _ => Err(format!(
            "pod has several containers, pick one: {}",
            names.join(", ")
        )),
    }
}

#[allow(clippy::too_many_arguments)]
async fn exec_session(
    socket: WebSocket,
    state: Arc<AppState>,
    username: String,
    namespace: String,
    pod: String,
    container: String,
    command: Vec<&'static str>,
    _slot: tokio::sync::OwnedSemaphorePermit,
) -> serde_json::Value {
    use portable_pty::{native_pty_system, CommandBuilder, PtySize};
    use std::sync::atomic::{AtomicU64, Ordering};

    let (mut sender, mut receiver) = socket.split();
    let started = tokio::time::Instant::now();
    let mut transcript = TranscriptRecorder::new(capture_transcript_lines());

    let pty_system = native_pty_system();
    let pair = match pty_system.openpty(PtySize {
        rows: 24,
        cols: 80,
        pixel_width: 0,
        pixel_height: 0,
    }) {
        Ok(pair) => pair,
        Err(e) => {
            let _ = sender
                .send(Message::Text(
                    format!("\r\n\x1b[31mCannot create a PTY: {e}\x1b[0m\r\n").into(),
                ))
                .await;
            return transcript.finish(0, &username, "pty creation failed");
        }
    };

    let mut cmd = CommandBuilder::new(kubectl_binary());
    // The PTY's CommandBuilder has its own environment handling, so the
    // shared scrub helper cannot be used; apply the same allowlist.
    cmd.env_clear();
    for key in crate::proc::allowlist() {
        if let Ok(value) = std::env::var(key) {
            if !value.is_empty() {
                cmd.env(key, value);
            }
        }
    }
    for a in kubeconfig_args() {
        cmd.arg(a);
    }
    for a in [
        "exec", "-i", "--tty", &pod, "-n", &namespace, "-c", &container, "--",
    ] {
        cmd.arg(a);
    }
    for a in &command {
        cmd.arg(a);
    }

    let mut child = match pair.slave.spawn_command(cmd) {
        Ok(c) => c,
        Err(e) => {
            let _ = sender
                .send(Message::Text(
                    format!("\r\n\x1b[31mCannot create the exec session: {e}\x1b[0m\r\n").into(),
                ))
                .await;
            return transcript.finish(0, &username, "exec spawn failed");
        }
    };
    drop(pair.slave);

    let mut reader = match pair.master.try_clone_reader() {
        Ok(r) => r,
        Err(e) => {
            let _ = sender
                .send(Message::Text(
                    format!("\r\n\x1b[31mCannot read the PTY: {e}\x1b[0m\r\n").into(),
                ))
                .await;
            return transcript.finish(0, &username, "pty reader failed");
        }
    };
    let mut writer = match pair.master.take_writer() {
        Ok(w) => w,
        Err(e) => {
            let _ = sender
                .send(Message::Text(
                    format!("\r\n\x1b[31mCannot write the PTY: {e}\x1b[0m\r\n").into(),
                ))
                .await;
            return transcript.finish(0, &username, "pty writer failed");
        }
    };

    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    std::thread::spawn(move || {
        use std::io::Read;
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if out_tx.blocking_send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    let bytes_out = Arc::new(AtomicU64::new(0));
    let bytes_out_task = bytes_out.clone();
    let output_task = tokio::spawn(async move {
        while let Some(chunk) = out_rx.recv().await {
            bytes_out_task.fetch_add(chunk.len() as u64, Ordering::Relaxed);
            if sender
                .send(Message::Text(
                    String::from_utf8_lossy(&chunk).into_owned().into(),
                ))
                .await
                .is_err()
            {
                break;
            }
        }
        let _ = sender.close().await;
    });

    let master = pair.master;
    let limits = session_limits();
    let mut last_input = started;
    let mut revalidate = tokio::time::interval(ws_revalidate_interval());
    revalidate.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    revalidate.tick().await; // skip immediate tick
    let mut ldap_failures: u8 = 0;
    let mut reason = "client closed the socket";
    loop {
        let deadline = (started + limits.max).min(last_input + limits.idle);
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => {
                reason = if last_input + limits.idle < started + limits.max {
                    "idle timeout"
                } else {
                    "maximum session duration"
                };
                break;
            }
            _ = revalidate.tick() => {
                match revalidate_admin_session(&state, &username).await {
                    SessionCheck::Valid => {
                        ldap_failures = 0;
                    }
                    SessionCheck::Revoked(why) => {
                        tracing::warn!("terminal session revoked for {username}: {why}");
                        reason = why;
                        break;
                    }
                    SessionCheck::Unavailable(err) => {
                        ldap_failures = ldap_failures.saturating_add(1);
                        tracing::warn!("terminal session revalidation error ({ldap_failures}/2) for {username}: {err}");
                        if ldap_failures >= 2 {
                            reason = "directory unavailable during session revalidation";
                            break;
                        }
                    }
                }
            }
            msg = receiver.next() => {
                let Some(msg) = msg else { break };
                last_input = tokio::time::Instant::now();
                match msg {
                    Ok(Message::Binary(data)) => {
                        use std::io::Write;
                        if data.len() > (256 << 10) {
                            break;
                        }
                        transcript.note_input(&data);
                        if writer.write_all(&data).is_err() {
                            break;
                        }
                        let _ = writer.flush();
                    }
                    Ok(Message::Text(text)) => {
                        // Control message: apply a window resize to the PTY. Cap the
                        // frame so a client cannot make the API parse megabytes of
                        // JSON per keystroke (SEC-2026-B14).
                        if text.len() > 4096 {
                            break;
                        }
                        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                            if value.get("type").and_then(|v| v.as_str()) == Some("resize") {
                                let cols = value.get("cols").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
                                let rows = value.get("rows").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
                                if cols > 0 && rows > 0 && cols <= 1000 && rows <= 1000 {
                                    let _ = master.resize(PtySize {
                                        rows,
                                        cols,
                                        pixel_width: 0,
                                        pixel_height: 0,
                                    });
                                }
                            }
                        }
                    }
                    Ok(Message::Close(_)) | Err(_) => break,
                    _ => {}
                }
            }
        }
    }
    tracing::info!("terminal session ended: {reason}");
    let _ = child.kill();
    // Closing the receiver makes the PTY reader thread's blocking_send fail, so
    // it exits instead of pinning a thread until the kernel closes the pty.
    output_task.abort();
    let _ = output_task.await;
    // Reap the child; an unreaped portable-pty child becomes a zombie per
    // session because the API is not PID 1.
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::task::spawn_blocking(move || {
            let mut child = child;
            let _ = child.wait();
        }),
    )
    .await;
    transcript.note_output(bytes_out.load(Ordering::Relaxed) as usize);
    transcript.finish(started.elapsed().as_millis() as u64, &username, reason)
}

#[cfg(test)]
mod tests {
    use super::{logs_slots, origin_allowed, resolve_container, session_limits, shell_command};
    use axum::http::{header::HOST, HeaderMap};

    #[test]
    fn log_streams_are_bounded_by_a_session_slot_pool() {
        let limit = session_limits().max_sessions;
        let held: Vec<_> = (0..limit)
            .map(|_| {
                logs_slots()
                    .clone()
                    .try_acquire_owned()
                    .expect("a free log slot")
            })
            .collect();
        assert!(
            logs_slots().clone().try_acquire_owned().is_err(),
            "a full pool must refuse another log stream (429 path)"
        );
        drop(held);
        assert!(
            logs_slots().clone().try_acquire_owned().is_ok(),
            "released slots are reusable"
        );
    }

    fn headers(origin: Option<&str>, host: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(HOST, host.parse().unwrap());
        if let Some(o) = origin {
            h.insert(axum::http::header::ORIGIN, o.parse().unwrap());
        }
        h
    }

    #[test]
    fn absent_origin_is_a_non_browser_client() {
        assert!(origin_allowed(&headers(None, "naslos.local"), &[]));
    }

    #[test]
    fn same_authority_over_https_is_allowed() {
        assert!(origin_allowed(
            &headers(Some("https://naslos.local"), "naslos.local"),
            &[]
        ));
        assert!(origin_allowed(
            &headers(Some("https://naslos.local:8443"), "naslos.local:8443"),
            &[]
        ));
    }

    #[test]
    fn a_port_mismatch_is_refused() {
        assert!(!origin_allowed(
            &headers(Some("https://naslos.local:8443"), "naslos.local"),
            &[]
        ));
        assert!(!origin_allowed(
            &headers(Some("https://naslos.local"), "naslos.local:8443"),
            &[]
        ));
    }

    #[test]
    fn foreign_origins_are_refused() {
        assert!(!origin_allowed(
            &headers(Some("https://evil.naslos.local"), "naslos.local"),
            &[]
        ));
        assert!(!origin_allowed(
            &headers(Some("https://evil.example"), "naslos.local"),
            &[]
        ));
        assert!(!origin_allowed(
            &headers(Some("https://naslos.local/terminal"), "naslos.local"),
            &[]
        ));
    }

    #[test]
    fn http_and_opaque_origins_are_refused() {
        // A downgraded origin must not borrow the session (R-028a).
        assert!(!origin_allowed(
            &headers(Some("http://naslos.local"), "naslos.local"),
            &[]
        ));
        assert!(!origin_allowed(&headers(Some("null"), "naslos.local"), &[]));
        assert!(!origin_allowed(
            &headers(Some("file://naslos.local"), "naslos.local"),
            &[]
        ));
    }

    #[test]
    fn an_sso_domain_is_not_an_origin_expansion() {
        assert!(!origin_allowed(
            &headers(Some("https://sso.example"), "naslos.local"),
            &[]
        ));
    }

    #[test]
    fn forwarded_host_cannot_override_host() {
        // A proxy that forwarded the client's X-Forwarded-Host must not make a
        // foreign Origin look same-origin.
        let mut h = headers(Some("https://evil.example"), "naslos.local");
        h.insert("x-forwarded-host", "evil.example".parse().unwrap());
        assert!(!origin_allowed(&h, &[]));
    }

    #[test]
    fn an_empty_or_blank_shell_defaults_to_sh() {
        let expected = vec!["/usr/bin/env", "TERM=xterm-256color", "/bin/sh"];
        assert_eq!(
            shell_command("").unwrap(),
            expected,
            "an empty shell should default to sh"
        );
        assert_eq!(
            shell_command("   ").unwrap(),
            expected,
            "a blank shell should default to sh"
        );
    }

    #[test]
    fn supported_shells_are_trimmed_and_case_insensitive() {
        assert_eq!(
            shell_command(" Bash ").unwrap(),
            vec!["/usr/bin/env", "TERM=xterm-256color", "/bin/bash", "-l"],
            "bash should run as a login shell"
        );
        assert_eq!(
            shell_command("ZSH").unwrap(),
            vec!["/usr/bin/env", "TERM=xterm-256color", "/bin/zsh", "-l"],
            "zsh should run as a login shell"
        );
        assert_eq!(
            shell_command("ash").unwrap(),
            vec!["/usr/bin/env", "TERM=xterm-256color", "/bin/ash"],
            "ash should map to /bin/ash"
        );
    }

    #[test]
    fn unsupported_shells_list_the_supported_set() {
        let err = shell_command("fish").expect_err("fish is not a supported shell");
        assert!(
            err.contains("unsupported shell"),
            "error should say the shell is unsupported: {err}"
        );
        for shell in ["bash", "sh", "ash", "zsh"] {
            assert!(
                err.contains(shell),
                "error should list the supported shell {shell}: {err}"
            );
        }
    }

    fn pod_with_containers(names: &[&str]) -> serde_json::Value {
        let containers: Vec<serde_json::Value> = names
            .iter()
            .map(|name| serde_json::json!({ "name": name }))
            .collect();
        serde_json::json!({ "spec": { "containers": containers } })
    }

    #[test]
    fn a_requested_container_must_exist_in_the_pod() {
        let pod = pod_with_containers(&["app", "sidecar"]);
        assert_eq!(
            resolve_container(&pod, "app"),
            Ok("app".to_string()),
            "an existing container should resolve to its own name"
        );
        let err = resolve_container(&pod, "missing").expect_err("a missing container must fail");
        assert!(
            err.contains("no container"),
            "error should say the container was not found: {err}"
        );
        assert!(
            err.contains("app") && err.contains("sidecar"),
            "error should list both pod containers: {err}"
        );
    }

    #[test]
    fn an_empty_request_asks_for_a_container_when_several_exist() {
        let pod = pod_with_containers(&["app", "sidecar"]);
        let err = resolve_container(&pod, "").expect_err("several containers need a choice");
        assert!(
            err.contains("pick one"),
            "error should ask the caller to pick a container: {err}"
        );
    }

    #[test]
    fn an_empty_request_resolves_the_only_container() {
        let pod = pod_with_containers(&["solo"]);
        assert_eq!(
            resolve_container(&pod, ""),
            Ok("solo".to_string()),
            "a single container should resolve without an explicit request"
        );
    }

    #[test]
    fn pods_without_containers_are_rejected() {
        let empty = pod_with_containers(&[]);
        assert_eq!(
            resolve_container(&empty, ""),
            Err("pod has no containers".to_string()),
            "a pod with no containers must be rejected"
        );

        let malformed = serde_json::json!({ "metadata": { "name": "no-spec" } });
        assert_eq!(
            resolve_container(&malformed, ""),
            Err("pod has no containers".to_string()),
            "a pod without a spec should behave like a pod with no containers"
        );
    }

    #[test]
    fn exec_target_allows_only_naslos_terminal_in_workload_namespace() {
        let term = serde_json::json!({
            "metadata": { "labels": { "app.kubernetes.io/name": "naslos-terminal" } }
        });
        let agent = serde_json::json!({
            "metadata": { "labels": { "app.kubernetes.io/name": "naslos-agent" } }
        });
        assert!(super::exec_target_allowed(
            &term,
            "naslos-terminal-abc12-xyz",
            "naslos-privileged",
            "shell",
            "naslos-privileged",
            false,
        )
        .is_ok());
        assert!(super::exec_target_allowed(
            &agent,
            "naslos-agent-123",
            "naslos-privileged",
            "agent",
            "naslos-privileged",
            false,
        )
        .is_err());
        assert!(super::exec_target_allowed(
            &term,
            "spoofed-pod-123",
            "naslos-privileged",
            "shell",
            "naslos-privileged",
            false,
        )
        .is_err());
        assert!(super::exec_target_allowed(
            &term,
            "naslos-terminal-abc12-xyz",
            "naslos-privileged",
            "sidecar",
            "naslos-privileged",
            false,
        )
        .is_err());
        assert!(super::exec_target_allowed(
            &term,
            "naslos-terminal-abc12-xyz",
            "naslos",
            "shell",
            "naslos-privileged",
            false,
        )
        .is_err());
        assert!(super::exec_target_allowed(
            &agent,
            "naslos-agent-123",
            "naslos-privileged",
            "agent",
            "naslos-privileged",
            true,
        )
        .is_ok());
    }

    #[test]
    fn transcript_recorder_omits_lines_by_default_and_redacts_when_opted_in() {
        let mut default_rec = super::TranscriptRecorder::new(false);
        default_rec.note_input(b"super-secret-sudo-password\r");
        let default_summary = default_rec.finish(100, "alice", "client closed the socket");
        assert_eq!(default_summary["lineCount"], 1);
        assert!(
            default_summary.get("commands").is_none(),
            "default mode must not persist raw keystroke lines"
        );

        let mut rec = super::TranscriptRecorder::new(true);
        rec.note_input(b"zpool status\r");
        rec.note_input(b"\x1b[A\x1b[31mls -la\x7f\n");
        rec.note_input(b"API_TOKEN=supersecret mysql -pmypass --password otherpass\r");
        rec.note_input(b"aborted\x03");
        let summary = rec.finish(420, "alice", "client closed the socket");
        assert_eq!(summary["actor"], "alice");
        assert_eq!(summary["commandCount"], 3);
        assert_eq!(
            summary["commands"],
            serde_json::json!([
                "zpool status",
                "ls -l",
                "API_TOKEN=[REDACTED] mysql -p[REDACTED] --password [REDACTED]"
            ])
        );
    }

    #[test]
    fn session_revalidator_revokes_disabled_or_demoted_admins() {
        let active = crate::identity::Person {
            uid: "alice".into(),
            enabled: true,
            ..Default::default()
        };
        let disabled = crate::identity::Person {
            uid: "alice".into(),
            enabled: false,
            ..Default::default()
        };
        let admins = vec!["naslos_admins".to_string()];
        let users = vec!["naslos_users".to_string()];
        assert_eq!(
            super::evaluate_admin_person(&active, &admins),
            super::SessionCheck::Valid
        );
        assert_eq!(
            super::evaluate_admin_person(&disabled, &admins),
            super::SessionCheck::Revoked("account disabled")
        );
        assert_eq!(
            super::evaluate_admin_person(&active, &users),
            super::SessionCheck::Revoked("admin privileges revoked")
        );
    }

    #[test]
    fn terminal_chart_renders_pods_exec_admission_guard() {
        let template = include_str!("../../../../charts/naslos/templates/terminal.yaml");
        assert!(template.contains("ValidatingAdmissionPolicy"));
        assert!(template.contains("terminal-exec-guard"));
        assert!(template.contains("pods/exec"));
        assert!(template.contains("naslos-terminal-"));
    }
}
