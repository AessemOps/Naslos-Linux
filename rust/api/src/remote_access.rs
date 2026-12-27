//! NetBird remote access enrolment API (FR-NB, package N2).
//!
//! The Talos `siderolabs/netbird` extension is configured by an
//! `ExtensionServiceConfig` document. This module owns the guarded apply
//! (try-mode with a watchdog and revert to the previous machine config), the
//! setup-key custody (only the `naslos-netbird-setup` Secret and a private
//! transient patch file), the post-enrolment document replacement that drops
//! `NB_SETUP_KEY`, status reads (`ext-netbird` service + `wt0`) and the
//! remote-access lost/restored alerts. The NetBird management/signal/relay
//! servers are never hosted here (D7) and no NetBird API token is stored (D8).

use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::network::config::MachineConfig;
use crate::node_settings::{
    RemoteAccessSettings, DEFAULT_NETBIRD_MANAGEMENT_URL as DEFAULT_MANAGEMENT_URL,
};
use crate::notifications::{
    Notification, EVENT_REMOTE_ACCESS_LOST, EVENT_REMOTE_ACCESS_RESTORED, SEVERITY_ERROR,
    SEVERITY_WARNING,
};
use crate::state::AppState;

/// The Secret holding the one-off setup key until enrolment completes.
pub const SETUP_SECRET_NAME: &str = "naslos-netbird-setup";
/// The Secret data field the setup key is stored under.
pub const SETUP_SECRET_FIELD: &str = "setupKey";
/// The NetBird extension name in the machine config.
pub const EXTENSION_NAME: &str = "netbird";
/// The Talos service resource ID for the NetBird extension.
pub const SERVICE_ID: &str = "ext-netbird";
/// The NetBird WireGuard interface link name.
pub const NETBIRD_LINK: &str = "wt0";

const MODE_LIVE: &str = "no-reboot";
const MODE_TRY: &str = "try";
const VERIFY_WINDOW_SECONDS: i64 = 45;
const DEFAULT_POLL_SECONDS: u64 = 10;
const MIN_POLL_SECONDS: u64 = 2;
const MAX_POLL_SECONDS: u64 = 300;
const MAX_SETUP_KEY_LEN: usize = 256;

/// A guarded remote-access API error, mapped to an HTTP status by the handler.
#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: u16,
    pub message: String,
}

impl ApiError {
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: 400,
            message: message.into(),
        }
    }
    pub fn conflict(message: impl Into<String>) -> Self {
        Self {
            status: 409,
            message: message.into(),
        }
    }
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self {
            status: 503,
            message: message.into(),
        }
    }
    pub fn backend(message: impl Into<String>) -> Self {
        Self {
            status: 502,
            message: message.into(),
        }
    }
    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            status: 500,
            message: message.into(),
        }
    }
}

/// The narrow Talos surface remote access needs. Implemented by the real CLI
/// adapter and by a fake in tests, like `network::Node`.
#[async_trait]
pub trait Node: Send + Sync {
    fn configured(&self) -> bool {
        true
    }
    async fn machine_config(&self) -> Result<String, String>;
    async fn patch(&self, patch: &str, mode: &str) -> Result<(), String>;
    async fn replace(&self, config: &str, mode: &str) -> Result<(), String>;
    async fn addresses(&self) -> Result<Vec<Value>, String>;
    async fn services(&self) -> Result<Vec<Value>, String>;
    async fn hostname(&self) -> Option<String> {
        None
    }
}

#[async_trait]
impl Node for crate::talos::TalosClient {
    async fn machine_config(&self) -> Result<String, String> {
        crate::talos::TalosClient::machine_config(self).await
    }
    async fn patch(&self, patch: &str, mode: &str) -> Result<(), String> {
        crate::talos::TalosClient::patch_config(self, patch, mode).await
    }
    async fn replace(&self, config: &str, mode: &str) -> Result<(), String> {
        crate::talos::TalosClient::replace_config(self, config, mode).await
    }
    async fn addresses(&self) -> Result<Vec<Value>, String> {
        crate::talos::TalosClient::addresses(self).await
    }
    async fn services(&self) -> Result<Vec<Value>, String> {
        crate::talos::TalosClient::services(self).await
    }
    async fn hostname(&self) -> Option<String> {
        crate::talos::TalosClient::hostname(self).await
    }
}

pub struct UnavailableNode;

#[async_trait]
impl Node for UnavailableNode {
    fn configured(&self) -> bool {
        false
    }
    async fn machine_config(&self) -> Result<String, String> {
        Err("Talos is not configured on this instance".into())
    }
    async fn patch(&self, _: &str, _: &str) -> Result<(), String> {
        Err("Talos is not configured on this instance".into())
    }
    async fn replace(&self, _: &str, _: &str) -> Result<(), String> {
        Err("Talos is not configured on this instance".into())
    }
    async fn addresses(&self) -> Result<Vec<Value>, String> {
        Err("Talos is not configured on this instance".into())
    }
    async fn services(&self) -> Result<Vec<Value>, String> {
        Err("Talos is not configured on this instance".into())
    }
}

/// Secret store for the setup key. Production uses Kubernetes; tests use an
/// in-memory store.
#[async_trait]
pub trait KeyStore: Send + Sync {
    fn configured(&self) -> bool {
        true
    }
    async fn store(&self, key: &str) -> Result<(), String>;
    async fn purge(&self) -> Result<(), String>;
    async fn pending(&self) -> bool;
}

/// The Kubernetes key-custody implementation (`naslos-netbird-setup` in the
/// `datasetEncryption.keysNamespace` namespace, default `naslos-keys`).
pub struct KubeKeyStore {
    kube: Arc<crate::kube::Client>,
    namespace: String,
}

impl KubeKeyStore {
    pub fn new(kube: Arc<crate::kube::Client>, namespace: &str) -> Self {
        Self {
            kube,
            namespace: namespace.to_string(),
        }
    }

    pub fn from_env(kube: Arc<crate::kube::Client>) -> Self {
        Self::new(kube, &crate::dataset_encryption::keys_namespace())
    }
}

#[async_trait]
impl KeyStore for KubeKeyStore {
    async fn store(&self, key: &str) -> Result<(), String> {
        let mut data = std::collections::HashMap::new();
        data.insert(SETUP_SECRET_FIELD.to_string(), key.to_string());
        self.kube
            .write_secret(&self.namespace, SETUP_SECRET_NAME, &data)
            .await
    }
    async fn purge(&self) -> Result<(), String> {
        self.kube
            .delete("secret", SETUP_SECRET_NAME, &self.namespace)
            .await
    }
    async fn pending(&self) -> bool {
        matches!(
            self.kube
                .get_json("secret", SETUP_SECRET_NAME, &self.namespace)
                .await,
            Ok(Some(_))
        )
    }
}

pub struct UnavailableKeyStore;

#[async_trait]
impl KeyStore for UnavailableKeyStore {
    fn configured(&self) -> bool {
        false
    }
    async fn store(&self, _: &str) -> Result<(), String> {
        Err("the Kubernetes client is unavailable; cannot store the setup key".into())
    }
    async fn purge(&self) -> Result<(), String> {
        Err("the Kubernetes client is unavailable; cannot purge the setup key".into())
    }
    async fn pending(&self) -> bool {
        false
    }
}

/// The setup key is never formatted into errors or logs.
struct SetupKey(String);

impl SetupKey {
    fn expose(&self) -> &str {
        &self.0
    }
    fn redact(&self, message: &str) -> String {
        if self.0.is_empty() {
            return message.to_string();
        }
        message.replace(&self.0, "<redacted>")
    }
}

impl std::fmt::Debug for SetupKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SetupKey(<redacted>)")
    }
}

impl Drop for SetupKey {
    fn drop(&mut self) {
        self.0.clear();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Applying,
    Verifying,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChangeRecord {
    phase: Phase,
    management_url: String,
    previous_settings: RemoteAccessSettings,
    /// The full machine-config snapshot taken before any patch, so a failed
    /// or unconfirmed change reverts every field including the certSAN.
    previous_config: String,
    previous_cert_sans: Vec<String>,
    applied_at: DateTime<Utc>,
    deadline: DateTime<Utc>,
}

#[derive(Default, Serialize, Deserialize)]
struct Stored {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending: Option<ChangeRecord>,
}

struct Runtime {
    pending: Option<ChangeRecord>,
    last_poll: Option<DateTime<Utc>>,
    last_connected: Option<bool>,
}

/// Owns the pending guarded change and the periodic status/alert state.
pub struct Manager {
    node: Arc<dyn Node>,
    keys: Arc<dyn KeyStore>,
    path: String,
    runtime: Mutex<Runtime>,
    /// Serializes PUT/DELETE so two writes cannot race a guarded change.
    operation: tokio::sync::Mutex<()>,
}

impl Manager {
    pub fn new(node: Arc<dyn Node>, keys: Arc<dyn KeyStore>, path: &str) -> Arc<Self> {
        let manager = Self {
            node,
            keys,
            path: path.to_string(),
            runtime: Mutex::new(Runtime {
                pending: None,
                last_poll: None,
                last_connected: None,
            }),
            operation: tokio::sync::Mutex::new(()),
        };
        manager.load();
        Arc::new(manager)
    }

    pub fn from_env(
        talos: Option<Arc<crate::talos::TalosClient>>,
        kube: Option<Arc<crate::kube::Client>>,
    ) -> Arc<Self> {
        let path = std::env::var("REMOTE_ACCESS_STATE")
            .unwrap_or_else(|_| "/var/lib/naslos/remote-access.json".to_string());
        let node: Arc<dyn Node> = match talos {
            Some(client) => client,
            None => Arc::new(UnavailableNode),
        };
        let keys: Arc<dyn KeyStore> = match kube {
            Some(kube) => Arc::new(KubeKeyStore::from_env(kube)),
            None => Arc::new(UnavailableKeyStore),
        };
        Self::new(node, keys, &path)
    }

    pub fn unavailable() -> Arc<Self> {
        Self::new(Arc::new(UnavailableNode), Arc::new(UnavailableKeyStore), "")
    }

    fn load(&self) {
        if self.path.is_empty() {
            return;
        }
        let Ok(data) = std::fs::read(&self.path) else {
            return;
        };
        match serde_json::from_slice::<Stored>(&data) {
            Ok(stored) => self.runtime.lock().unwrap().pending = stored.pending,
            Err(e) => tracing::warn!("could not parse the remote access state store: {e}"),
        }
    }

    fn persist(&self, pending: &Option<ChangeRecord>) {
        if self.path.is_empty() {
            return;
        }
        let stored = Stored {
            pending: pending.clone(),
        };
        let data = match serde_json::to_vec_pretty(&stored) {
            Ok(data) => data,
            Err(e) => {
                tracing::warn!("could not encode the remote access state store: {e}");
                return;
            }
        };
        if let Err(e) = crate::chartsrepo::write_atomic(&self.path, &data, 0o600, 0o750) {
            tracing::warn!("could not save the remote access state store: {e}");
        }
    }

    fn pending_record(&self) -> Option<ChangeRecord> {
        self.runtime.lock().unwrap().pending.clone()
    }

    fn pending(&self) -> bool {
        self.runtime.lock().unwrap().pending.is_some()
    }

    fn set_pending(&self, record: Option<ChangeRecord>) {
        let mut runtime = self.runtime.lock().unwrap();
        runtime.pending = record;
        self.persist(&runtime.pending);
    }

    fn last_poll(&self) -> Option<DateTime<Utc>> {
        self.runtime.lock().unwrap().last_poll
    }

    fn record_poll(&self, at: DateTime<Utc>) {
        self.runtime.lock().unwrap().last_poll = Some(at);
    }

    /// Record one live connection observation and return the alert transition.
    pub fn observe(&self, enabled: bool, connected: bool) -> Option<AlertTransition> {
        let mut runtime = self.runtime.lock().unwrap();
        let (transition, next) = alert_transition(runtime.last_connected, enabled, connected);
        runtime.last_connected = next;
        transition
    }
}

/// A request to `PUT /api/remote-access/netbird`. The key is deliberately not
/// part of any response or persisted settings document.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PutRequest {
    #[serde(default)]
    pub setup_key: String,
    #[serde(default)]
    pub management_url: Option<String>,
    #[serde(default)]
    pub allow_private_management_url: bool,
}

/// The status document for `GET|PUT|DELETE /api/remote-access/netbird`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusView {
    pub enabled: bool,
    pub management_url: String,
    pub service_state: &'static str,
    pub netbird_ip: Option<String>,
    pub connected: bool,
    pub last_apply: Option<DateTime<Utc>>,
    pub last_poll: Option<DateTime<Utc>>,
    pub setup_key_pending: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertTransition {
    Lost,
    Restored,
}

pub struct AlertSpec {
    pub event: &'static str,
    pub title: &'static str,
    pub message: String,
    pub severity: &'static str,
    pub tag: &'static str,
}

/// The pure transition rule: only changes while enabled alert, and the first
/// observation establishes the baseline (so a slow start during enrolment
/// does not raise a false "lost" alert).
pub fn alert_transition(
    previous: Option<bool>,
    enabled: bool,
    connected: bool,
) -> (Option<AlertTransition>, Option<bool>) {
    if !enabled {
        return (None, None);
    }
    match previous {
        None => (None, Some(connected)),
        Some(true) if !connected => (Some(AlertTransition::Lost), Some(false)),
        Some(false) if connected => (Some(AlertTransition::Restored), Some(true)),
        Some(value) => (None, Some(value)),
    }
}

pub fn alert_spec(transition: AlertTransition) -> AlertSpec {
    match transition {
        AlertTransition::Lost => AlertSpec {
            event: EVENT_REMOTE_ACCESS_LOST,
            title: "Remote access lost",
            message: "NetBird remote access stopped: the ext-netbird service or its wt0 address is down while remote access is enabled.".to_string(),
            severity: SEVERITY_ERROR,
            tag: "remote-access",
        },
        AlertTransition::Restored => AlertSpec {
            event: EVENT_REMOTE_ACCESS_RESTORED,
            title: "Remote access restored",
            message: "NetBird remote access is back: the ext-netbird service is running with a wt0 address.".to_string(),
            severity: SEVERITY_WARNING,
            tag: "remote-access",
        },
    }
}

fn spawn_alert(state: &Arc<AppState>, transition: AlertTransition) {
    let spec = alert_spec(transition);
    let notifications = state.notifications.clone();
    let webhook = state.webhook.clone();
    let smtp = state.smtp.clone();
    let syslog = state.syslog.clone();
    tokio::spawn(async move {
        let notif = Notification {
            title: spec.title.to_string(),
            message: spec.message,
            severity: spec.severity.to_string(),
            tags: vec![spec.tag.to_string()],
        };
        crate::webhook::deliver_logged(
            &notifications,
            &webhook,
            &smtp,
            &syslog,
            spec.event,
            &notif,
        )
        .await;
    });
}

/// Validate and bound the setup key without ever echoing it in an error.
pub fn validate_setup_key(key: &str) -> Result<(), String> {
    if key.is_empty() {
        return Err("setupKey is required".to_string());
    }
    if key.len() > MAX_SETUP_KEY_LEN {
        return Err(format!(
            "setupKey is too long (maximum {MAX_SETUP_KEY_LEN} characters)"
        ));
    }
    if key.chars().any(|c| {
        !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+' | '/' | '=' | '~'))
    }) {
        return Err(
            "setupKey must contain only letters, digits, '-', '_', '.', '+', '/', '=' or '~'"
                .to_string(),
        );
    }
    Ok(())
}

/// Canonicalize a management URL and enforce the D7/FR-NB-03 rules: https
/// only, no credentials/query/fragment/path, and an SSRF guard for private,
/// loopback, link-local, CGNAT and other non-routable ranges unless the
/// operator explicitly opts in with `allowPrivateManagementUrl`.
pub async fn validate_management_url(raw: &str, allow_private: bool) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("managementUrl must not be empty".to_string());
    }
    let url = reqwest::Url::parse(trimmed).map_err(|_| "invalid managementUrl".to_string())?;
    if url.scheme() != "https" {
        return Err("managementUrl must use https".to_string());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("managementUrl must not embed credentials".to_string());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("managementUrl must not carry a query or fragment".to_string());
    }
    let path = url.path();
    if !path.is_empty() && path != "/" {
        return Err("managementUrl must be an origin without a path".to_string());
    }
    let host_raw = url
        .host_str()
        .ok_or_else(|| "managementUrl has no host".to_string())?;
    let host_trimmed = host_raw.trim_matches(['[', ']']);
    if host_trimmed.is_empty() {
        return Err("managementUrl has no host".to_string());
    }
    let port = url.port_or_known_default().unwrap_or(443);
    if port == 0 {
        return Err("managementUrl has an invalid port".to_string());
    }

    let canonical_host;
    if let Ok(ip) = host_trimmed.parse::<IpAddr>() {
        if management_ip_blocked(&ip, allow_private) {
            return Err(blocked_url_message());
        }
        canonical_host = host_trimmed.to_string();
    } else {
        let host = crate::alert_transport::normalize_host(host_trimmed)
            .map_err(|e| format!("invalid managementUrl host: {e}"))?;
        let lower = host.trim_end_matches('.').to_ascii_lowercase();
        if !allow_private && is_private_hostname(&lower) {
            return Err(blocked_url_message());
        }
        // Best-effort resolution: a resolvable name pointing into a blocked
        // range is refused now; an unresolvable name is left for the node's
        // NetBird client (the API does not connect to it). Literal addresses
        // are always checked above, and localhost is checked by name.
        if let Ok(Ok(addrs)) = tokio::time::timeout(
            Duration::from_secs(2),
            tokio::net::lookup_host((host.as_str(), port)),
        )
        .await
        {
            for addr in addrs {
                if management_ip_blocked(&addr.ip(), allow_private) {
                    return Err(blocked_url_message());
                }
            }
        }
        canonical_host = lower;
    }
    Ok(format!("https://{canonical_host}:{port}"))
}

fn blocked_url_message() -> String {
    "managementUrl resolves to a private, loopback, link-local or CGNAT address; set allowPrivateManagementUrl to permit it".to_string()
}

fn is_private_hostname(host: &str) -> bool {
    host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".lan")
        || host == "metadata.google.internal"
}

/// Whether a management-server address is blocked. Without the explicit
/// opt-in this matches the repository's shared SSRF policy; with the opt-in
/// private, loopback, link-local and CGNAT ranges are allowed while
/// multicast/unspecified/broadcast/documentation/reserved ranges stay blocked.
pub fn management_ip_blocked(ip: &IpAddr, allow_private: bool) -> bool {
    let ip = canonical_ip(*ip);
    if !allow_private {
        return crate::ddns::drivers::blocked_ip(&ip);
    }
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_multicast()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_documentation()
                || o[0] == 0
                || (o[0] == 192 && o[1] == 0 && o[2] == 0)
                || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
                || o[0] >= 240
        }
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            v6.is_multicast()
                || v6.is_unspecified()
                || (first == 0x0064 && v6.segments()[1] == 0xff9b)
                || first == 0x2002
                || (first == 0x2001 && v6.segments()[1] == 0x0db8)
        }
    }
}

fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        other => other,
    }
}

/// Whether the machine config already has an `ExtensionServiceConfig` named
/// `netbird`, which decides whether the apply patch must replace the document.
pub fn has_netbird_extension(raw: &str) -> bool {
    for doc in serde_yaml::Deserializer::from_str(raw) {
        let Ok(value) = serde_yaml::Value::deserialize(doc) else {
            continue;
        };
        if value.get("kind").and_then(|v| v.as_str()) == Some("ExtensionServiceConfig")
            && value.get("name").and_then(|v| v.as_str()) == Some(EXTENSION_NAME)
        {
            return true;
        }
    }
    false
}

fn extension_doc(environment: Vec<String>) -> Value {
    json!({
        "apiVersion": "v1alpha1",
        "kind": "ExtensionServiceConfig",
        "name": EXTENSION_NAME,
        "environment": environment,
    })
}

fn delete_extension_doc() -> Value {
    json!({
        "apiVersion": "v1alpha1",
        "kind": "ExtensionServiceConfig",
        "name": EXTENSION_NAME,
        "$patch": "delete",
    })
}

fn join_docs(docs: &[Value]) -> Result<String, String> {
    let mut out = String::new();
    for doc in docs {
        if !out.is_empty() {
            out.push_str("---\n");
        }
        let yaml = serde_yaml::to_string(doc)
            .map_err(|e| format!("encoding a machine-config patch: {e}"))?;
        out.push_str(&yaml);
    }
    Ok(out)
}

fn environment_with_key(key: &str, management_url: &str) -> Vec<String> {
    let mut env = vec![format!("NB_SETUP_KEY={key}")];
    if management_url != DEFAULT_MANAGEMENT_URL {
        env.push(format!("NB_MANAGEMENT_URL={management_url}"));
    }
    env
}

/// Build the guarded initial `ExtensionServiceConfig` patch. The setup key is
/// only in this in-memory document (written to a private 0600 file by
/// `TalosClient`); `NB_ADMIN_URL` is never set. When a `netbird` document
/// already exists the patch replaces it with a delete-selector document first
/// so Talos strategic merge cannot concatenate `environment` slices.
pub fn apply_document(existing: bool, key: &str, management_url: &str) -> Result<String, String> {
    let mut docs = Vec::new();
    if existing {
        docs.push(delete_extension_doc());
    }
    docs.push(extension_doc(environment_with_key(key, management_url)));
    join_docs(&docs)
}

/// Build the post-enrolment document replacement that drops `NB_SETUP_KEY`:
/// one delete-selector document for `name: netbird` plus a fresh document with
/// a non-empty environment (`NB_LOG_LEVEL=info`, and `NB_MANAGEMENT_URL` for a
/// custom management server). A fresh environment avoids strategic-merge
/// concatenation.
pub fn replacement_document(management_url: &str) -> Result<String, String> {
    let mut env = vec!["NB_LOG_LEVEL=info".to_string()];
    if management_url != DEFAULT_MANAGEMENT_URL {
        env.push(format!("NB_MANAGEMENT_URL={management_url}"));
    }
    join_docs(&[delete_extension_doc(), extension_doc(env)])
}

/// Build the document-removal patch used by DELETE (stops `ext-netbird`).
pub fn delete_document() -> Result<String, String> {
    join_docs(&[delete_extension_doc()])
}

/// The managed NAS dashboard hostname for remote access, when a managed
/// domain exists (`nas.<domain>`). No managed domain means rescue-by-IP only
/// (D8), so no certSAN is added.
pub fn managed_nas_domain(state: &AppState) -> Option<String> {
    let domains = state.domains.list();
    let chosen = domains
        .iter()
        .find(|d| d.primary && d.sso)
        .or_else(|| domains.iter().find(|d| d.sso))
        .or_else(|| domains.iter().find(|d| d.primary))
        .or_else(|| domains.first())?;
    if chosen.base_domain.trim().is_empty() {
        return None;
    }
    Some(format!(
        "nas.{}",
        chosen.base_domain.trim().to_ascii_lowercase()
    ))
}

/// The certSAN union pre-patch for `nas_domain`, unless the name is already in
/// `machine.certSANs` or is the node's own hostname/FQDN.
pub fn cert_san_patch(
    cfg: &MachineConfig,
    running_hostname: Option<&str>,
    nas_domain: &str,
) -> Option<String> {
    let wanted = nas_domain.trim().to_ascii_lowercase();
    if wanted.is_empty() {
        return None;
    }
    if cfg
        .cert_sans
        .iter()
        .any(|san| san.eq_ignore_ascii_case(&wanted))
    {
        return None;
    }
    if cfg
        .hostname
        .as_ref()
        .is_some_and(|h| h.value.eq_ignore_ascii_case(&wanted))
    {
        return None;
    }
    if running_hostname.is_some_and(|h| h.trim().eq_ignore_ascii_case(&wanted)) {
        return None;
    }
    let mut sans = cfg.cert_sans.clone();
    sans.push(wanted);
    serde_json::to_string(&json!({ "machine": { "certSANs": sans } })).ok()
}

fn service_state(services: &[Value]) -> &'static str {
    for value in services {
        let id = value
            .get("metadata")
            .and_then(|m| m.get("id"))
            .and_then(Value::as_str);
        if id == Some(SERVICE_ID) {
            let running = value
                .get("spec")
                .and_then(|s| s.get("running"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            return if running { "running" } else { "stopped" };
        }
    }
    "absent"
}

fn netbird_ip(addresses: &[Value]) -> Option<String> {
    let by_link = crate::talos::addresses_by_link(addresses);
    by_link.get(NETBIRD_LINK).cloned()
}

pub struct LiveStatus {
    pub service_state: &'static str,
    pub netbird_ip: Option<String>,
    pub connected: bool,
}

/// Map a `talosctl get svc` result and a `talosctl get addresses` result to
/// the status document fields.
pub fn map_live(services: &[Value], addresses: &[Value]) -> LiveStatus {
    let state = service_state(services);
    let ip = netbird_ip(addresses);
    let connected = state == "running" && ip.is_some();
    LiveStatus {
        service_state: state,
        netbird_ip: ip,
        connected,
    }
}

async fn read_live(node: &dyn Node) -> Result<LiveStatus, String> {
    let services = node.services().await?;
    let addresses = node.addresses().await?;
    Ok(map_live(&services, &addresses))
}

fn poll_interval() -> Duration {
    let seconds = std::env::var("REMOTE_ACCESS_POLL_SECONDS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_POLL_SECONDS)
        .clamp(MIN_POLL_SECONDS, MAX_POLL_SECONDS);
    Duration::from_secs(seconds)
}

/// The bounded periodic poll interval (FR-NB-08).
pub fn configured_poll_interval() -> Duration {
    poll_interval()
}

/// `GET /api/remote-access/netbird`.
pub async fn status(state: &Arc<AppState>) -> Result<StatusView, ApiError> {
    state
        .node_settings
        .require_loaded()
        .map_err(ApiError::internal)?;
    let manager = &state.remote_access;
    if !manager.node.configured() {
        return Err(ApiError::unavailable(
            "Talos is not configured on this instance",
        ));
    }
    let live = read_live(manager.node.as_ref())
        .await
        .map_err(ApiError::backend)?;
    let now = Utc::now();
    manager.record_poll(now);
    let settings = state.node_settings.remote_access();
    if settings.enabled && !manager.pending() {
        if let Some(transition) = manager.observe(true, live.connected) {
            spawn_alert(state, transition);
        }
    } else if !settings.enabled {
        manager.observe(false, live.connected);
    }
    let setup_key_pending = manager.keys.pending().await;
    Ok(StatusView {
        enabled: settings.enabled,
        management_url: settings.management_url,
        service_state: live.service_state,
        netbird_ip: live.netbird_ip,
        connected: live.connected,
        last_apply: settings.last_apply,
        last_poll: manager.last_poll(),
        setup_key_pending,
    })
}

async fn revert_to_previous(state: &Arc<AppState>, record: &ChangeRecord) -> Result<(), String> {
    let manager = &state.remote_access;
    let node_result = manager
        .node
        .replace(&record.previous_config, MODE_LIVE)
        .await;
    let purge_result = manager.keys.purge().await;
    let settings_result = state
        .node_settings
        .update_remote_access(record.previous_settings.clone());
    if node_result.is_ok() {
        manager.set_pending(None);
    }
    node_result?;
    purge_result?;
    settings_result
}

/// `PUT /api/remote-access/netbird`.
pub async fn put(state: &Arc<AppState>, request: PutRequest) -> Result<StatusView, ApiError> {
    state
        .node_settings
        .require_loaded()
        .map_err(ApiError::internal)?;
    validate_setup_key(&request.setup_key).map_err(ApiError::bad_request)?;
    let management_url = match request
        .management_url
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        Some(raw) => validate_management_url(raw, request.allow_private_management_url)
            .await
            .map_err(ApiError::bad_request)?,
        None => DEFAULT_MANAGEMENT_URL.to_string(),
    };
    let key = SetupKey(request.setup_key);
    let manager = state.remote_access.clone();
    let _operation = manager.operation.lock().await;
    if !manager.node.configured() {
        return Err(ApiError::unavailable(
            "Talos is not configured on this instance",
        ));
    }
    if !manager.keys.configured() {
        return Err(ApiError::unavailable(
            "the Kubernetes client is unavailable; cannot store the setup key",
        ));
    }
    if manager.pending() {
        return Err(ApiError::conflict(
            "a remote access change is already in progress",
        ));
    }
    let raw = manager
        .node
        .machine_config()
        .await
        .map_err(|e| ApiError::unavailable(format!("reading the machine config: {e}")))?;
    let cfg = MachineConfig::parse(&raw).map_err(ApiError::backend)?;
    let existing = has_netbird_extension(&raw);
    let apply_patch = apply_document(existing, key.expose(), &management_url)
        .map_err(|e| ApiError::internal(key.redact(&e)))?;
    let running_hostname = manager.node.hostname().await;
    let cert_patch = managed_nas_domain(state)
        .and_then(|domain| cert_san_patch(&cfg, running_hostname.as_deref(), &domain));

    let previous_settings = state.node_settings.remote_access();
    let now = Utc::now();
    let mut record = ChangeRecord {
        phase: Phase::Applying,
        management_url: management_url.clone(),
        previous_settings: previous_settings.clone(),
        previous_config: raw.clone(),
        previous_cert_sans: cfg.cert_sans.clone(),
        applied_at: now,
        deadline: now + chrono::Duration::seconds(VERIFY_WINDOW_SECONDS),
    };
    // Persist the snapshot before writing the Secret or touching the node so
    // a crash mid-apply can always revert and purge.
    manager.set_pending(Some(record.clone()));
    if let Err(e) = manager.keys.store(key.expose()).await {
        manager.set_pending(None);
        return Err(ApiError::backend(key.redact(&e)));
    }

    if let Some(patch) = cert_patch.as_deref() {
        if let Err(e) = manager.node.patch(patch, MODE_LIVE).await {
            let message = key.redact(&e);
            let _ = revert_to_previous(state, &record).await;
            return Err(ApiError::backend(format!(
                "applying the certificate SAN update: {message}"
            )));
        }
    }
    if let Err(e) = manager.node.patch(&apply_patch, MODE_TRY).await {
        let message = key.redact(&e);
        let _ = revert_to_previous(state, &record).await;
        return Err(ApiError::backend(format!(
            "applying the NetBird configuration: {message}"
        )));
    }
    let applied_at = Utc::now();
    record.phase = Phase::Verifying;
    record.applied_at = applied_at;
    record.deadline = applied_at + chrono::Duration::seconds(VERIFY_WINDOW_SECONDS);
    manager.set_pending(Some(record));

    let settings = RemoteAccessSettings {
        management_url,
        enabled: true,
        last_apply: Some(applied_at),
    };
    if let Err(e) = state.node_settings.update_remote_access(settings) {
        // Best effort: put the prior document and settings back and drop the
        // stored key.
        let record = manager
            .pending_record()
            .ok_or_else(|| ApiError::internal("remote access state disappeared"))?;
        let revert = revert_to_previous(state, &record).await;
        let message = match revert {
            Ok(()) => e,
            Err(revert_error) => format!("{e}; reverting the configuration failed: {revert_error}"),
        };
        return Err(ApiError::internal(format!(
            "saving node settings: {}",
            key.redact(&message)
        )));
    }
    status(state).await
}

/// `DELETE /api/remote-access/netbird`. Stops the local NetBird client by
/// removing the `ExtensionServiceConfig` document, purges the setup-key
/// Secret and clears the node settings. Server-side NetBird peer deletion is
/// not claimed (D8: no API token is stored); the management server may keep
/// the peer listed offline until its retention timeout.
pub async fn delete(state: &Arc<AppState>) -> Result<StatusView, ApiError> {
    state
        .node_settings
        .require_loaded()
        .map_err(ApiError::internal)?;
    let manager = state.remote_access.clone();
    let _operation = manager.operation.lock().await;
    if !manager.node.configured() {
        return Err(ApiError::unavailable(
            "Talos is not configured on this instance",
        ));
    }
    if !manager.keys.configured() {
        return Err(ApiError::unavailable(
            "the Kubernetes client is unavailable; cannot purge the setup key",
        ));
    }
    let raw = manager
        .node
        .machine_config()
        .await
        .map_err(|e| ApiError::unavailable(format!("reading the machine config: {e}")))?;
    if has_netbird_extension(&raw) {
        let delete_patch = delete_document().map_err(ApiError::internal)?;
        if let Err(e) = manager.node.patch(&delete_patch, MODE_LIVE).await {
            let _ = manager.node.replace(&raw, MODE_LIVE).await;
            return Err(ApiError::backend(format!(
                "removing the NetBird configuration: {e}"
            )));
        }
    }
    if let Err(e) = manager.keys.purge().await {
        let _ = manager.node.replace(&raw, MODE_LIVE).await;
        return Err(ApiError::backend(format!(
            "purging the NetBird setup key: {e}"
        )));
    }
    manager.set_pending(None);
    state
        .node_settings
        .update_remote_access(RemoteAccessSettings::default())
        .map_err(|e| ApiError::internal(format!("clearing node settings: {e}")))?;
    if let Err(e) = remove_managed_dns_records(state).await {
        tracing::warn!("removing NetBird DNS records failed: {e}");
    }
    manager.observe(false, false);
    status(state).await
}

/// DNS cleanup hook kept for the N3 API contract. N2 creates no DNS records,
/// so this is intentionally a no-op until N3 owns `nas.<domain>` records.
pub async fn remove_managed_dns_records(_state: &AppState) -> Result<(), String> {
    // TODO(N3): remove the managed `nas.<domain>` A record if this module
    // created it, following the FR-DNS-09 ownership rules.
    Ok(())
}

/// Retry or complete a pending guarded apply. Called by the watchdog loop and
/// by tests; there is no timer inside this module.
pub async fn advance_pending(state: &Arc<AppState>) {
    let manager = state.remote_access.clone();
    let Some(record) = manager.pending_record() else {
        return;
    };
    match record.phase {
        Phase::Applying => {
            // The API restarted mid-apply (or an earlier PUT failed to revert):
            // restore the snapshot and purge the pending key.
            let _operation = manager.operation.lock().await;
            if let Err(e) = revert_to_previous(state, &record).await {
                tracing::warn!("reverting an interrupted NetBird apply failed: {e}");
            }
        }
        Phase::Verifying => {
            let on_wire = manager
                .node
                .addresses()
                .await
                .ok()
                .and_then(|values| netbird_ip(&values))
                .is_some();
            if on_wire {
                let _operation = manager.operation.lock().await;
                // Re-check under the operation lock in case DELETE or a
                // status write raced with the poll.
                if manager.pending_record().map(|r| r.phase) == Some(Phase::Verifying) {
                    match replacement_document(&record.management_url) {
                        Ok(patch) => match manager.node.patch(&patch, MODE_LIVE).await {
                            Ok(()) => {
                                if let Err(e) = manager.keys.purge().await {
                                    tracing::warn!("purging the NetBird setup key failed: {e}");
                                }
                                manager.set_pending(None);
                                let mut settings = state.node_settings.remote_access();
                                settings.enabled = true;
                                settings.management_url = record.management_url.clone();
                                settings.last_apply = Some(Utc::now());
                                if let Err(e) = state.node_settings.update_remote_access(settings) {
                                    tracing::warn!("recording the NetBird apply failed: {e}");
                                }
                            }
                            Err(e) => {
                                tracing::warn!("replacing the NetBird document failed: {e}");
                                if let Err(e) = revert_to_previous(state, &record).await {
                                    tracing::warn!("reverting the NetBird apply failed: {e}");
                                }
                            }
                        },
                        Err(e) => {
                            tracing::warn!("building the NetBird replacement failed: {e}");
                            if let Err(e) = revert_to_previous(state, &record).await {
                                tracing::warn!("reverting the NetBird apply failed: {e}");
                            }
                        }
                    }
                }
            } else if Utc::now() >= record.deadline {
                let _operation = manager.operation.lock().await;
                if manager.pending_record().map(|r| r.deadline) == Some(record.deadline) {
                    if let Err(e) = revert_to_previous(state, &record).await {
                        tracing::warn!("reverting the timed-out NetBird apply failed: {e}");
                    }
                }
            }
        }
    }
}

async fn poll_once(state: &Arc<AppState>) {
    let manager = &state.remote_access;
    if !manager.node.configured() {
        return;
    }
    let settings = state.node_settings.remote_access();
    if !settings.enabled {
        manager.observe(false, false);
        return;
    }
    if let Ok(live) = read_live(manager.node.as_ref()).await {
        manager.record_poll(Utc::now());
        // Do not alert during an in-flight guarded apply: the first
        // post-enrolment observation establishes the alert baseline.
        if !manager.pending() {
            if let Some(transition) = manager.observe(true, live.connected) {
                spawn_alert(state, transition);
            }
        }
    }
}

/// Advance the guarded apply and poll the live status once. Used by the
/// background loop's due poll and by tests.
pub async fn tick(state: &Arc<AppState>) {
    advance_pending(state).await;
    poll_once(state).await;
}

/// Background status/alert poll and guarded-apply watchdog loop. The guarded
/// apply advances every watchdog tick (well inside Talos's try window); the
/// live status poll runs on the bounded `REMOTE_ACCESS_POLL_SECONDS` cadence.
pub async fn run(state: Arc<AppState>) {
    const WATCHDOG_TICK: Duration = Duration::from_secs(2);
    let poll_every = poll_interval();
    let mut last_poll: Option<tokio::time::Instant> = None;
    loop {
        advance_pending(&state).await;
        let due = last_poll.is_none_or(|at| at.elapsed() >= poll_every);
        if due && state.node_settings.remote_access().enabled {
            poll_once(&state).await;
            last_poll = Some(tokio::time::Instant::now());
        } else if !state.node_settings.remote_access().enabled {
            state.remote_access.observe(false, false);
            last_poll = Some(tokio::time::Instant::now());
        }
        tokio::time::sleep(WATCHDOG_TICK).await;
    }
}

#[cfg(test)]
#[path = "remote_access_tests.rs"]
mod tests;
