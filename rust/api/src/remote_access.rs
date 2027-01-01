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

use crate::apps::DnsState;
use crate::dnsrecords::ManagementDns;
use crate::network::config::MachineConfig;
use crate::node_settings::{
    RemoteAccessSettings, DEFAULT_NETBIRD_MANAGEMENT_URL as DEFAULT_MANAGEMENT_URL,
};
use crate::notifications::{
    Notification, EVENT_REMOTE_ACCESS_CLEANUP_FAILED, EVENT_REMOTE_ACCESS_LOST,
    EVENT_REMOTE_ACCESS_RESTORED, SEVERITY_ERROR, SEVERITY_WARNING,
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
const SETTLE_WINDOW_SECONDS: i64 = 30;
const SETTLE_MIN_SECONDS: i64 = 10;
const DEFAULT_POLL_SECONDS: u64 = 10;
const MIN_POLL_SECONDS: u64 = 2;
const MAX_POLL_SECONDS: u64 = 300;
const MAX_SETUP_KEY_LEN: usize = 256;
const CLEANUP_MAX_ATTEMPTS: u32 = 8;
const CLEANUP_MAX_BACKOFF_SECONDS: i64 = 120;
const CLEANUP_ERROR_MAX_CHARS: usize = 300;
/// Re-query the DNS provider for out-of-band edits/deletes on a bounded
/// cadence (FR-NB-09; 6 polls at the default 10 s is one minute).
const DNS_VERIFY_INTERVAL_POLLS: u64 = 6;
/// Re-read `machine.certSANs` on the same bounded cadence (review finding 7).
const CERT_SAN_VERIFY_INTERVAL_POLLS: u64 = 6;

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
        zeroize_string(&mut self.0);
    }
}

/// Overwrite a String's bytes with volatile zeros before clearing it, so a
/// setup key or a key-bearing patch does not remain in freed process memory.
pub(crate) fn zeroize_string(value: &mut String) {
    let len = value.len();
    let ptr = value.as_mut_ptr();
    for i in 0..len {
        // SAFETY: `i` is within the initialized bytes of `value`.
        unsafe {
            std::ptr::write_volatile(ptr.add(i), 0);
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    value.clear();
}

/// A String whose heap bytes are volatile-wiped when it goes out of scope,
/// including on handler cancellation or panic.
struct ZeroizingString(String);

impl std::ops::Deref for ZeroizingString {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl Drop for ZeroizingString {
    fn drop(&mut self) {
        zeroize_string(&mut self.0);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Applying,
    Verifying,
    Finalizing,
    Settling,
    Reverting,
    Failed,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChangeRecord {
    #[serde(default)]
    id: String,
    phase: Phase,
    management_url: String,
    previous_settings: RemoteAccessSettings,
    /// The full machine-config snapshot taken before any patch, so a failed
    /// or unconfirmed change reverts every field including the certSAN. A
    /// pre-existing `NB_SETUP_KEY` is stripped before persisting this.
    previous_config: String,
    previous_cert_sans: Vec<String>,
    /// The managed certSAN ownership state before this guarded apply, so a
    /// rollback restores whether we owned the previous SAN.
    #[serde(default)]
    previous_managed_cert_san: Option<String>,
    applied_at: DateTime<Utc>,
    deadline: DateTime<Utc>,
    /// Earliest time the post-replacement settle window may complete. Kept
    /// across the restart so a pre-restart `connected` read cannot clear
    /// pending before the service actually stops/restarts.
    #[serde(default)]
    settle_ready_at: Option<DateTime<Utc>>,
    #[serde(default)]
    replace_done: bool,
    #[serde(default)]
    purge_done: bool,
    #[serde(default)]
    settings_done: bool,
    #[serde(default)]
    attempts: u32,
    #[serde(default)]
    retry_at: Option<DateTime<Utc>>,
    #[serde(default)]
    last_error: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Stored {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending: Option<ChangeRecord>,
    /// Ownership state for the managed `nas.<domain>` A record (FR-NB-09).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dns: Option<DnsState>,
    /// The `nas.<domain>` certSAN we added to `machine.certSANs` (FR-NB-07/09).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cert_san: Option<String>,
    /// Raw-IP Authelia sync state, persisted so a pending removal/retry
    /// survives a restart (pass-3 finding 5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    raw_sso_desired: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    raw_sso_applied: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    raw_sso_error: Option<String>,
}

struct Runtime {
    pending: Option<ChangeRecord>,
    last_poll: Option<DateTime<Utc>>,
    last_connected: Option<bool>,
    /// Bumps whenever pending state changes, so a status read that started
    /// before a settle completion cannot observe a stale sample afterwards.
    epoch: u64,
    /// Managed DNS record ownership state, persisted with the pending record.
    dns: Option<DnsState>,
    /// The managed `nas.<domain>` certSAN we added, persisted.
    managed_cert_san: Option<String>,
    /// Last certSAN reconcile error, surfaced in status.
    cert_san_error: Option<String>,
    /// Last desired/verified certSAN value and whether verification succeeded.
    cert_san_seen: Option<String>,
    cert_san_verified: bool,
    cert_san_verify_count: u64,
    /// Desired exact raw NetBird IP for Authelia fragments, plus the last
    /// successfully applied host and the last sync error (review finding 5).
    raw_sso_desired: Option<String>,
    raw_sso_applied: Option<String>,
    raw_sso_error: Option<String>,
    /// Poll counter for bounded out-of-band DNS verification.
    dns_verify_count: u64,
    /// Signature of the dashboard routes last applied successfully.
    route_key: Option<String>,
    /// Last dashboard-route reconcile error, surfaced in status.
    route_error: Option<String>,
}

/// Owns the pending guarded change and the periodic status/alert state.
pub struct Manager {
    node: Arc<dyn Node>,
    keys: Arc<dyn KeyStore>,
    path: String,
    runtime: Mutex<Runtime>,
    /// The managed-DNS provider (OVH/Cloudflare) for `nas.<domain>`.
    management_dns: Mutex<Option<Arc<dyn ManagementDns>>>,
    /// Serializes every DNS/route/Authelia/certSAN reconcile and every domain
    /// change or DELETE cleanup so an overlapping read/poll cannot create a
    /// duplicate record after cleanup (review finding 2).
    reconcile_lock: tokio::sync::Mutex<()>,
    /// Shared with the FR-NET manager: serializes every full-machine-config
    /// mutation (remote PUT/DELETE/watchdog and network start/tick/revert).
    config_lock: Arc<tokio::sync::Mutex<()>>,
}

impl Manager {
    pub fn new(node: Arc<dyn Node>, keys: Arc<dyn KeyStore>, path: &str) -> Arc<Self> {
        Self::new_with_lock(node, keys, path, Arc::new(tokio::sync::Mutex::new(())))
    }

    pub fn new_with_lock(
        node: Arc<dyn Node>,
        keys: Arc<dyn KeyStore>,
        path: &str,
        config_lock: Arc<tokio::sync::Mutex<()>>,
    ) -> Arc<Self> {
        let manager = Self {
            node,
            keys,
            path: path.to_string(),
            runtime: Mutex::new(Runtime {
                pending: None,
                last_poll: None,
                last_connected: None,
                epoch: 0,
                dns: None,
                managed_cert_san: None,
                cert_san_error: None,
                cert_san_seen: None,
                cert_san_verified: false,
                cert_san_verify_count: 0,
                raw_sso_desired: None,
                raw_sso_applied: None,
                raw_sso_error: None,
                dns_verify_count: 0,
                route_key: None,
                route_error: None,
            }),
            management_dns: Mutex::new(None),
            reconcile_lock: tokio::sync::Mutex::new(()),
            config_lock,
        };
        manager.load();
        Arc::new(manager)
    }

    pub fn from_env(
        talos: Option<Arc<crate::talos::TalosClient>>,
        kube: Option<Arc<crate::kube::Client>>,
    ) -> Arc<Self> {
        Self::from_env_with_lock(talos, kube, Arc::new(tokio::sync::Mutex::new(())))
    }

    pub fn from_env_with_lock(
        talos: Option<Arc<crate::talos::TalosClient>>,
        kube: Option<Arc<crate::kube::Client>>,
        config_lock: Arc<tokio::sync::Mutex<()>>,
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
        Self::new_with_lock(node, keys, &path, config_lock)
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
            Ok(mut stored) => {
                let mut changed = false;
                if let Some(record) = stored.pending.as_mut() {
                    if record.id.is_empty() {
                        record.id = new_id();
                        changed = true;
                    }
                    match strip_setup_key_from_config(&record.previous_config) {
                        Ok(snapshot) => {
                            if snapshot != record.previous_config {
                                record.previous_config = snapshot;
                                changed = true;
                            }
                        }
                        Err(e) => {
                            tracing::warn!(
                                "refusing a persisted remote access snapshot that could not be sanitized: {e}"
                            );
                            record.previous_config.clear();
                            record.replace_done = true;
                            record.purge_done = false;
                            record.settings_done = false;
                            record.attempts = 0;
                            record.retry_at = None;
                            record.phase = Phase::Reverting;
                            record.last_error = Some(
                                "refused a machine-config snapshot that could not be sanitized"
                                    .to_string(),
                            );
                            changed = true;
                        }
                    }
                }
                if let Some(dns) = stored.dns.as_mut() {
                    let before = dns.provider_config.clone();
                    dns.sanitize();
                    if dns.provider_config != before {
                        changed = true;
                    }
                }
                {
                    let mut runtime = self.runtime.lock().unwrap();
                    runtime.pending = stored.pending;
                    runtime.dns = stored.dns;
                    runtime.managed_cert_san = stored.cert_san;
                    runtime.raw_sso_desired = stored.raw_sso_desired;
                    runtime.raw_sso_applied = stored.raw_sso_applied;
                    runtime.raw_sso_error = stored.raw_sso_error;
                }
                if changed {
                    let runtime = self.runtime.lock().unwrap();
                    self.persist_runtime(&runtime);
                }
            }
            Err(e) => tracing::warn!("could not parse the remote access state store: {e}"),
        }
    }

    fn persist_runtime(&self, runtime: &Runtime) {
        if self.path.is_empty() {
            return;
        }
        let stored = Stored {
            pending: runtime.pending.clone(),
            dns: runtime.dns.clone(),
            cert_san: runtime.managed_cert_san.clone(),
            raw_sso_desired: runtime.raw_sso_desired.clone(),
            raw_sso_applied: runtime.raw_sso_applied.clone(),
            raw_sso_error: runtime.raw_sso_error.clone(),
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

    /// Install the managed-DNS provider used for `nas.<domain>`.
    pub fn set_management_dns(&self, dns: Arc<dyn ManagementDns>) {
        *self.management_dns.lock().unwrap() = Some(dns);
    }

    fn management_dns(&self) -> Option<Arc<dyn ManagementDns>> {
        self.management_dns.lock().unwrap().clone()
    }

    /// Reconcile the public `share.<domain>` CNAME (FR-LINK-02) with the
    /// FR-DNS-09 ownership/conflict rules. `None` means no record is desired.
    /// The caller must hold `lock_reconcile()` and keep it across reading and
    /// persisting the owned state so concurrent reconciles cannot race.
    pub(crate) async fn reconcile_share_public_dns_locked(
        &self,
        base_domain: &str,
        fqdn: &str,
        previous: Option<&DnsState>,
    ) -> Option<DnsState> {
        let Some(dns) = self.management_dns() else {
            return previous.cloned();
        };
        dns.reconcile_public_cname(base_domain, fqdn, previous)
            .await
    }

    /// Delete an owned public share CNAME (adopted/foreign records are kept).
    /// The caller must hold `lock_reconcile()`.
    pub(crate) async fn delete_share_public_dns_locked(
        &self,
        state: &mut DnsState,
    ) -> Result<(), String> {
        let Some(dns) = self.management_dns() else {
            return Err("the managed DNS provider is unavailable".to_string());
        };
        dns.delete_public_cname(state).await
    }

    /// The persisted management DNS record ownership state.
    pub fn dns_state(&self) -> Option<DnsState> {
        self.runtime.lock().unwrap().dns.clone()
    }

    fn set_dns_state(&self, dns: Option<DnsState>) {
        let dns = dns.map(|mut dns| {
            dns.sanitize();
            dns
        });
        let mut runtime = self.runtime.lock().unwrap();
        if runtime.dns == dns {
            return;
        }
        runtime.dns = dns;
        self.persist_runtime(&runtime);
    }

    /// Serialize reconciles, domain changes and DELETE cleanup.
    pub(crate) async fn lock_reconcile(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.reconcile_lock.lock().await
    }

    /// Acquire the reconcile then config lock (always in this order).
    async fn lock_operation(
        &self,
    ) -> (
        tokio::sync::MutexGuard<'_, ()>,
        tokio::sync::MutexGuard<'_, ()>,
    ) {
        let reconcile = self.reconcile_lock.lock().await;
        let config = self.config_lock.lock().await;
        (reconcile, config)
    }

    fn managed_cert_san(&self) -> Option<String> {
        self.runtime.lock().unwrap().managed_cert_san.clone()
    }

    fn set_managed_cert_san(&self, cert_san: Option<String>) {
        let mut runtime = self.runtime.lock().unwrap();
        if runtime.managed_cert_san == cert_san {
            return;
        }
        runtime.managed_cert_san = cert_san;
        self.persist_runtime(&runtime);
    }

    fn cert_san_error(&self) -> Option<String> {
        self.runtime.lock().unwrap().cert_san_error.clone()
    }

    fn set_cert_san_error(&self, error: Option<String>) {
        self.runtime.lock().unwrap().cert_san_error = error.map(|e| truncate_error(&e));
    }

    /// The exact raw NetBird IP that Authelia fragments should include (the
    /// desired target, even while a sync retry is pending).
    pub fn raw_sso_host(&self) -> Option<String> {
        self.runtime.lock().unwrap().raw_sso_desired.clone()
    }

    fn set_raw_sso_desired(&self, host: Option<String>) {
        let mut runtime = self.runtime.lock().unwrap();
        if runtime.raw_sso_desired == host {
            return;
        }
        runtime.raw_sso_desired = host;
        self.persist_runtime(&runtime);
    }

    /// Whether the desired raw host has not been applied successfully yet
    /// (changed host or a previous failure).
    fn raw_sso_sync_pending(&self) -> bool {
        let runtime = self.runtime.lock().unwrap();
        runtime.raw_sso_error.is_some() || runtime.raw_sso_desired != runtime.raw_sso_applied
    }

    fn commit_raw_sso_applied(&self) {
        let mut runtime = self.runtime.lock().unwrap();
        runtime.raw_sso_applied = runtime.raw_sso_desired.clone();
        runtime.raw_sso_error = None;
        self.persist_runtime(&runtime);
    }

    fn set_raw_sso_error(&self, error: Option<String>) {
        let error = error.map(|e| truncate_error(&e));
        let mut runtime = self.runtime.lock().unwrap();
        if runtime.raw_sso_error == error {
            return;
        }
        runtime.raw_sso_error = error;
        self.persist_runtime(&runtime);
    }

    fn raw_sso_error(&self) -> Option<String> {
        self.runtime.lock().unwrap().raw_sso_error.clone()
    }

    /// Whether the last certSAN reconcile is settled for this desired value.
    fn cert_san_consistent(&self, desired: Option<&str>) -> bool {
        let runtime = self.runtime.lock().unwrap();
        if !runtime.cert_san_verified || runtime.cert_san_seen.as_deref() != desired {
            return false;
        }
        match desired {
            Some(wanted) => runtime
                .managed_cert_san
                .as_deref()
                .is_none_or(|managed| managed.eq_ignore_ascii_case(wanted)),
            None => runtime.managed_cert_san.is_none(),
        }
    }

    fn cert_san_verify_due(&self) -> bool {
        let mut runtime = self.runtime.lock().unwrap();
        runtime.cert_san_verify_count = runtime.cert_san_verify_count.wrapping_add(1);
        runtime
            .cert_san_verify_count
            .is_multiple_of(CERT_SAN_VERIFY_INTERVAL_POLLS)
    }

    fn mark_cert_san_reconciled(&self, desired: Option<String>, managed: Option<String>) {
        let mut runtime = self.runtime.lock().unwrap();
        runtime.cert_san_verified = true;
        runtime.cert_san_seen = desired;
        if runtime.managed_cert_san != managed {
            runtime.managed_cert_san = managed;
            self.persist_runtime(&runtime);
        }
    }

    /// Whether this poll should re-query the provider for out-of-band changes.
    fn dns_verify_due(&self) -> bool {
        let mut runtime = self.runtime.lock().unwrap();
        runtime.dns_verify_count = runtime.dns_verify_count.wrapping_add(1);
        runtime
            .dns_verify_count
            .is_multiple_of(DNS_VERIFY_INTERVAL_POLLS)
    }

    /// Whether a successful route apply with this signature is already active.
    fn route_key(&self) -> Option<String> {
        self.runtime.lock().unwrap().route_key.clone()
    }

    fn route_error(&self) -> Option<String> {
        self.runtime.lock().unwrap().route_error.clone()
    }

    fn record_route_success(&self, key: String) {
        let mut runtime = self.runtime.lock().unwrap();
        runtime.route_key = Some(key);
        runtime.route_error = None;
    }

    fn record_route_error(&self, error: String) {
        let mut runtime = self.runtime.lock().unwrap();
        runtime.route_key = None;
        runtime.route_error = Some(truncate_error(&error));
    }

    fn pending_record(&self) -> Option<ChangeRecord> {
        self.runtime.lock().unwrap().pending.clone()
    }

    /// Whether an active (non-terminal) pending change blocks mutations,
    /// alerts and the FR-NET peer check. A `Failed` record remains for the
    /// operator/DELETE to clear but stops blocking FR-NET.
    pub fn pending(&self) -> bool {
        self.runtime
            .lock()
            .unwrap()
            .pending
            .as_ref()
            .is_some_and(|record| record.phase != Phase::Failed)
    }

    fn set_pending(&self, record: Option<ChangeRecord>) {
        let mut runtime = self.runtime.lock().unwrap();
        runtime.pending = record;
        runtime.epoch = runtime.epoch.wrapping_add(1);
        self.persist_runtime(&runtime);
    }

    /// Change the phase/deadline of the pending record only when its id still
    /// matches. A phase change resets retry accounting. Returns the updated
    /// record under the lock's snapshot.
    fn transition(
        &self,
        id: &str,
        phase: Phase,
        deadline: Option<DateTime<Utc>>,
    ) -> Option<ChangeRecord> {
        let mut runtime = self.runtime.lock().unwrap();
        let updated = match runtime.pending.as_mut() {
            Some(record) if record.id == id && record.phase != Phase::Failed => {
                if record.phase != phase {
                    record.phase = phase;
                    record.attempts = 0;
                    record.retry_at = None;
                    if phase != Phase::Failed {
                        record.last_error = None;
                    }
                }
                if let Some(deadline) = deadline {
                    record.deadline = deadline;
                }
                Some(record.clone())
            }
            _ => None,
        };
        if updated.is_some() {
            runtime.epoch = runtime.epoch.wrapping_add(1);
            self.persist_runtime(&runtime);
        }
        updated
    }

    /// Transition to Verifying with the post-patch apply timestamp so
    /// `lastApply` never moves backwards when finalization retries or the API
    /// restarts.
    fn transition_verifying(
        &self,
        id: &str,
        applied_at: DateTime<Utc>,
        deadline: DateTime<Utc>,
    ) -> Option<ChangeRecord> {
        self.update_pending(id, |record| {
            if record.phase == Phase::Applying {
                record.phase = Phase::Verifying;
                record.applied_at = applied_at;
                record.deadline = deadline;
                record.attempts = 0;
                record.retry_at = None;
                record.last_error = None;
            }
        })
        .filter(|record| record.phase == Phase::Verifying)
    }

    /// Update the pending record when its id still matches, persisting it.
    fn update_pending(
        &self,
        id: &str,
        update: impl FnOnce(&mut ChangeRecord),
    ) -> Option<ChangeRecord> {
        let mut runtime = self.runtime.lock().unwrap();
        let updated = match runtime.pending.as_mut() {
            Some(record) if record.id == id => {
                update(record);
                Some(record.clone())
            }
            _ => None,
        };
        if updated.is_some() {
            runtime.epoch = runtime.epoch.wrapping_add(1);
            self.persist_runtime(&runtime);
        }
        updated
    }

    /// Record a failed cleanup attempt; increments attempts, sets exponential
    /// backoff, or moves the record to the terminal Failed state.
    fn record_failure(&self, id: &str, error: &str) -> Option<(ChangeRecord, bool)> {
        let now = Utc::now();
        let mut runtime = self.runtime.lock().unwrap();
        let result = match runtime.pending.as_mut() {
            Some(record) if record.id == id && record.phase != Phase::Failed => {
                record.attempts = record.attempts.saturating_add(1);
                record.last_error = Some(truncate_error(error));
                if record.attempts >= CLEANUP_MAX_ATTEMPTS {
                    record.phase = Phase::Failed;
                    record.retry_at = None;
                    Some((record.clone(), true))
                } else {
                    record.retry_at = Some(
                        now + chrono::Duration::seconds(cleanup_backoff_seconds(record.attempts)),
                    );
                    Some((record.clone(), false))
                }
            }
            _ => None,
        };
        if result.is_some() {
            runtime.epoch = runtime.epoch.wrapping_add(1);
            self.persist_runtime(&runtime);
        }
        result
    }

    /// Enter the post-replacement settle window (minimum and maximum waits).
    fn transition_settling(&self, id: &str) -> Option<ChangeRecord> {
        let now = Utc::now();
        let mut runtime = self.runtime.lock().unwrap();
        let updated = match runtime.pending.as_mut() {
            Some(record) if record.id == id && record.phase == Phase::Finalizing => {
                record.phase = Phase::Settling;
                record.attempts = 0;
                record.retry_at = None;
                record.last_error = None;
                record.deadline = now + chrono::Duration::seconds(SETTLE_WINDOW_SECONDS);
                record.settle_ready_at = Some(now + chrono::Duration::seconds(SETTLE_MIN_SECONDS));
                Some(record.clone())
            }
            _ => None,
        };
        if updated.is_some() {
            runtime.epoch = runtime.epoch.wrapping_add(1);
            self.persist_runtime(&runtime);
        }
        updated
    }

    /// Finish a settled enrolment: clear pending and derive the alert
    /// baseline from the actual live observation. Returns the transition (if
    /// any) for the caller to raise, atomically with the pending check.
    fn complete_settle(&self, observed_connected: Option<bool>) -> Option<AlertTransition> {
        let mut runtime = self.runtime.lock().unwrap();
        runtime.pending = None;
        runtime.epoch = runtime.epoch.wrapping_add(1);
        let transition = match observed_connected {
            Some(connected) => {
                let (transition, next) = alert_transition(runtime.last_connected, true, connected);
                runtime.last_connected = next;
                transition
            }
            // A failed live read is not an observed down transition: keep the
            // existing baseline and emit no alert.
            None => None,
        };
        self.persist_runtime(&runtime);
        transition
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

    /// Token captured before a live status read; a completion/phase change
    /// during the read bumps the epoch and discards the stale sample.
    fn observation_token(&self) -> u64 {
        self.runtime.lock().unwrap().epoch
    }

    /// Observe the live sample only if the pending state did not change while
    /// it was being read and no active guarded change suppresses alerts.
    fn observe_if_current(
        &self,
        token: u64,
        enabled: bool,
        connected: bool,
    ) -> Option<AlertTransition> {
        let mut runtime = self.runtime.lock().unwrap();
        if runtime.epoch != token {
            return None;
        }
        if runtime
            .pending
            .as_ref()
            .is_some_and(|record| record.phase != Phase::Failed)
        {
            return None;
        }
        let (transition, next) = alert_transition(runtime.last_connected, enabled, connected);
        runtime.last_connected = next;
        transition
    }
}

fn truncate_error(message: &str) -> String {
    let mut out: String = message.chars().take(CLEANUP_ERROR_MAX_CHARS).collect();
    if message.chars().count() > CLEANUP_ERROR_MAX_CHARS {
        out.push_str("...");
    }
    out
}

/// Exponential backoff in seconds for cleanup retries: 2, 4, 8, 16, 32, 64,
/// then 120 seconds capped.
pub fn cleanup_backoff_seconds(attempts: u32) -> i64 {
    let shift = attempts.min(7);
    (1i64 << shift).min(CLEANUP_MAX_BACKOFF_SECONDS)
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
    /// A terminal cleanup record awaits DELETE to clear the stuck state.
    pub cleanup_failed: bool,
    /// The managed DNS domain selected for `nas.<domain>`, when one exists.
    pub managed_domain: Option<String>,
    /// `nas.<managed-domain>` when a managed DNS domain exists.
    pub management_hostname: Option<String>,
    /// The primary dashboard URL: `https://nas.<domain>` when a managed domain
    /// exists, otherwise the raw NetBird IP rescue URL.
    pub dashboard_url: Option<String>,
    /// `https://<netbird-ip>` for rescue access without a managed domain.
    pub rescue_dashboard_url: Option<String>,
    /// Ownership/state of the managed `nas.<domain>` A record.
    pub management_dns: Option<DnsState>,
    /// Last error reconciling the dashboard routes, if any.
    pub management_route_error: Option<String>,
    /// Last error reconciling the Talos API certSAN list, if any.
    pub management_cert_san_error: Option<String>,
    /// Last error syncing the raw-IP exact host into Authelia, if any.
    pub management_authelia_error: Option<String>,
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

pub fn cleanup_failed_alert_spec(error: &str, attempts: u32) -> AlertSpec {
    AlertSpec {
        event: EVENT_REMOTE_ACCESS_CLEANUP_FAILED,
        title: "Remote access cleanup failed",
        message: format!(
            "NetBird cleanup failed after {attempts} attempts and stops blocking other changes; run DELETE /api/remote-access/netbird to clear it. Last error: {error}"
        ),
        severity: SEVERITY_ERROR,
        tag: "remote-access",
    }
}

fn spawn_cleanup_failed_alert(state: &Arc<AppState>, error: &str, attempts: u32) {
    let spec = cleanup_failed_alert_spec(error, attempts);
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
    validate_management_url_with_resolver(raw, allow_private, |host, port| async move {
        resolve_management_host(&host, port).await
    })
    .await
}

async fn resolve_management_host(host: &str, port: u16) -> Option<Vec<IpAddr>> {
    tokio::time::timeout(
        Duration::from_secs(2),
        tokio::net::lookup_host((host, port)),
    )
    .await
    .ok()
    .and_then(|result| result.ok())
    .map(|addrs| addrs.map(|addr| addr.ip()).collect())
}

async fn validate_management_url_with_resolver<F, Fut>(
    raw: &str,
    allow_private: bool,
    resolver: F,
) -> Result<String, String>
where
    F: FnOnce(String, u16) -> Fut,
    Fut: std::future::Future<Output = Option<Vec<IpAddr>>>,
{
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
        canonical_host = match ip {
            IpAddr::V6(v6) => format!("[{}]", v6),
            IpAddr::V4(v4) => v4.to_string(),
        };
    } else {
        let host = crate::alert_transport::normalize_host(host_trimmed)
            .map_err(|e| format!("invalid managementUrl host: {e}"))?;
        let lower = host.trim_end_matches('.').to_ascii_lowercase();
        if !allow_private && is_private_hostname(&lower) {
            return Err(blocked_url_message());
        }
        // A resolvable name pointing into a blocked range is refused now.
        // Without the private opt-in, a name that cannot be resolved or times
        // out is also refused (fail closed): accepting an unverified hostname
        // could let it point at a private address later. With the opt-in, an
        // unresolvable name is left for the node's NetBird client.
        match resolver(host.clone(), port).await {
            Some(addrs) if !addrs.is_empty() => {
                for ip in addrs {
                    if management_ip_blocked(&ip, allow_private) {
                        return Err(blocked_url_message());
                    }
                }
            }
            _ if !allow_private => {
                return Err(format!(
                    "managementUrl host {host:?} could not be resolved; refusing an unverified hostname (set allowPrivateManagementUrl to skip this check)"
                ));
            }
            _ => {}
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

/// A column-0 YAML document start (`---`) or end (`...`) marker, optionally
/// followed by whitespace and/or a `#` comment. Indented markers (for example
/// inside a block scalar) are ordinary body content.
fn is_yaml_document_marker(line: &str) -> bool {
    let bare = line.trim_end_matches(['\r', '\n']);
    let rest = if let Some(rest) = bare.strip_prefix("---") {
        rest
    } else if let Some(rest) = bare.strip_prefix("...") {
        rest
    } else {
        return false;
    };
    if rest.is_empty() {
        return true;
    }
    if !rest.starts_with([' ', '\t']) {
        return false;
    }
    let tail = rest.trim_start_matches([' ', '\t']);
    tail.is_empty() || tail.starts_with('#')
}

fn split_yaml_documents(raw: &str) -> Vec<(String, String)> {
    let mut docs = Vec::new();
    let mut separator = String::new();
    let mut body = String::new();
    for line in raw.split_inclusive('\n') {
        if is_yaml_document_marker(line) {
            if !body.is_empty() || !separator.is_empty() {
                docs.push((std::mem::take(&mut separator), std::mem::take(&mut body)));
            }
            separator = line.to_string();
        } else {
            body.push_str(line);
        }
    }
    if !body.is_empty() || !separator.is_empty() {
        docs.push((separator, body));
    }
    docs
}

/// Remove any pre-existing `NB_SETUP_KEY` from a machine-config snapshot
/// before persisting or restoring it. Only the netbird
/// `ExtensionServiceConfig` document is rewritten; every other document and
/// separator is kept byte-for-byte. A key-free document keeps its other
/// environment entries (or gets `NB_LOG_LEVEL=info` if removing the key would
/// leave it empty).
pub fn strip_setup_key_from_config(raw: &str) -> Result<String, String> {
    if raw.is_empty() {
        return Ok(String::new());
    }
    let mut changed = false;
    let mut out = String::new();
    for (separator, body) in split_yaml_documents(raw) {
        if body.trim().is_empty() {
            out.push_str(&separator);
            out.push_str(&body);
            continue;
        }
        let mut value: serde_yaml::Value = serde_yaml::from_str(&body)
            .map_err(|e| format!("could not sanitize the machine config snapshot: {e}"))?;
        let is_netbird = value.get("kind").and_then(|v| v.as_str())
            == Some("ExtensionServiceConfig")
            && value.get("name").and_then(|v| v.as_str()) == Some(EXTENSION_NAME);
        let mut doc_changed = false;
        if is_netbird {
            if let Some(env) = value
                .get_mut("environment")
                .and_then(|v| v.as_sequence_mut())
            {
                let before = env.len();
                env.retain(|item| {
                    !item
                        .as_str()
                        .is_some_and(|entry| entry.starts_with("NB_SETUP_KEY="))
                });
                if env.len() != before {
                    doc_changed = true;
                    changed = true;
                }
                if env.is_empty() && before > 0 {
                    env.push(serde_yaml::Value::String("NB_LOG_LEVEL=info".to_string()));
                }
            }
            if let Some(env) = value.get("environment").and_then(|v| v.as_sequence()) {
                if env.iter().any(|item| {
                    item.as_str()
                        .is_some_and(|entry| entry.starts_with("NB_SETUP_KEY="))
                }) {
                    return Err(
                        "could not remove NB_SETUP_KEY from the machine config snapshot"
                            .to_string(),
                    );
                }
            }
        }
        out.push_str(&separator);
        if doc_changed {
            let mut rendered = serde_yaml::to_string(&value)
                .map_err(|e| format!("could not encode the sanitized machine config: {e}"))?;
            if !body.ends_with('\n') && rendered.ends_with('\n') {
                rendered.pop();
            }
            if body.contains("\r\n") {
                rendered = rendered.replace('\n', "\r\n");
            }
            out.push_str(&rendered);
        } else {
            out.push_str(&body);
        }
    }
    if !changed {
        return Ok(raw.to_string());
    }
    Ok(out)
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

/// The managed DNS-supporting domain chosen for `nas.<domain>` (OVH or
/// Cloudflare providers only). CertSAN, status, DNS and routes all derive from
/// this one selection (review finding 9).
fn select_managed_domain(domains: &[crate::certs::Domain]) -> Option<crate::certs::Domain> {
    let usable = |d: &&crate::certs::Domain| {
        crate::dnsrecords::provider_supported(&d.dns_provider) && !d.base_domain.trim().is_empty()
    };
    domains
        .iter()
        .filter(usable)
        .find(|d| d.primary && d.sso)
        .or_else(|| domains.iter().filter(usable).find(|d| d.sso))
        .or_else(|| domains.iter().filter(usable).find(|d| d.primary))
        .or_else(|| domains.iter().find(usable))
        .cloned()
}

pub fn managed_dns_domain(state: &AppState) -> Option<crate::certs::Domain> {
    select_managed_domain(&state.domains.list())
}

/// The selected managed domain's base name (lowercase), if any. Used by the
/// Private exposure snapshot at startup and on every remote-access reconcile.
pub fn selected_managed_domain_base(domains: &[crate::certs::Domain]) -> Option<String> {
    select_managed_domain(domains).map(|domain| domain.base_domain.trim().to_ascii_lowercase())
}

/// The managed NAS dashboard hostname for remote access (`nas.<domain>`), or
/// `None` without a managed DNS domain (D8 rescue-by-IP only). CertSAN, status,
/// DNS and routes all use this same selected domain.
pub fn managed_nas_domain(state: &AppState) -> Option<String> {
    managed_dns_domain(state).map(|domain| management_hostname(&domain).1)
}

/// The management hostname (`nas.<domain>`) for a managed domain.
pub fn management_hostname(domain: &crate::certs::Domain) -> (String, String) {
    let base = domain.base_domain.trim().to_ascii_lowercase();
    let host = format!("nas.{base}");
    (base, host)
}

fn valid_netbird_ipv4(raw: Option<&str>) -> Option<String> {
    raw.and_then(|value| value.trim().parse::<std::net::Ipv4Addr>().ok())
        .map(|ip| ip.to_string())
}

/// Reconcile the managed `nas.<domain>` A record with the live remote-access
/// state. Public entry point that serializes on the reconcile lock.
pub async fn reconcile_managed_dns(
    state: &AppState,
    enabled: bool,
    connected: bool,
    netbird_ip: Option<&str>,
) -> Option<DnsState> {
    let _guard = state.remote_access.lock_reconcile().await;
    reconcile_managed_dns_locked(state, enabled, connected, netbird_ip).await
}

/// Only published while enabled and connected with a managed DNS domain;
/// removed on disconnect/disable or when no managed domain remains. The fast
/// path is re-verified against the provider on a bounded cadence so an
/// out-of-band delete/edit/conflict is detected.
async fn reconcile_managed_dns_locked(
    state: &AppState,
    enabled: bool,
    connected: bool,
    netbird_ip: Option<&str>,
) -> Option<DnsState> {
    let manager = &state.remote_access;
    let previous = manager.dns_state();
    let desired = enabled && connected;
    let domain = if desired {
        managed_dns_domain(state)
    } else {
        None
    };
    let ip = if desired {
        valid_netbird_ipv4(netbird_ip)
    } else {
        None
    };
    if let (Some(domain), Some(ip)) = (domain, ip) {
        let (base, host) = management_hostname(&domain);
        let unchanged = previous.as_ref().is_some_and(|prev| {
            prev.status == "ok"
                && prev.fqdn == host
                && prev.target == ip
                && prev.provider == domain.dns_provider
                && prev.base_domain == base
                && !prev.record_id.is_empty()
                && prev.pending_cleanup.is_none()
        });
        if unchanged && !manager.dns_verify_due() {
            return previous;
        }
        let Some(dns) = manager.management_dns() else {
            return previous;
        };
        let next = dns
            .reconcile_management_record(&base, &host, &ip, previous.as_ref())
            .await;
        if next.status != "ok" {
            tracing::warn!(
                "management DNS record for {host} failed: {}",
                crate::logsafe::field(&next.error)
            );
        }
        if Some(&next) != previous.as_ref() {
            manager.set_dns_state(Some(next.clone()));
        }
        return Some(next);
    }
    if let Err(e) = remove_managed_dns_records_locked(state).await {
        tracing::warn!("removing the management DNS record failed: {e}");
    }
    manager.dns_state()
}

/// Delete an owned `nas.<domain>` A record (adopted records are never
/// deleted). Public entry point that serializes on the reconcile lock.
pub async fn remove_managed_dns_records(state: &AppState) -> Result<(), String> {
    let _guard = state.remote_access.lock_reconcile().await;
    remove_managed_dns_records_locked(state).await
}

/// Lock-held variant. Persists an error state on failure so the next reconcile
/// retries and status reports it.
async fn remove_managed_dns_records_locked(state: &AppState) -> Result<(), String> {
    let manager = &state.remote_access;
    let Some(mut previous) = manager.dns_state() else {
        return Ok(());
    };
    let has_main = previous.owned && !previous.record_id.is_empty();
    if !has_main && previous.pending_cleanup.is_none() && !previous.refresh_pending {
        manager.set_dns_state(None);
        return Ok(());
    }
    let Some(dns) = manager.management_dns() else {
        return Err("the managed DNS provider is unavailable".to_string());
    };
    match dns.delete_management_record(&mut previous).await {
        Ok(()) => {
            manager.set_dns_state(None);
            Ok(())
        }
        Err(error) if error.starts_with("provider mismatch:") => {
            // Legacy state from before identity snapshots: the old provider
            // client can no longer be reconstructed, so release the state
            // rather than permanently blocking domain DELETE / update.
            tracing::warn!(
                "clearing legacy management DNS state after a provider mismatch: {error}"
            );
            manager.set_dns_state(None);
            Ok(())
        }
        Err(error) => {
            let mut failed = previous;
            failed.status = "error".to_string();
            failed.error = error.clone();
            failed.updated_at = Some(Utc::now());
            manager.set_dns_state(Some(failed));
            Err(error)
        }
    }
}

/// Remove the management record when its domain is deleted or its provider /
/// credentials change (before the credentials Secret and domain record go
/// away). Public entry point that serializes on the reconcile lock.
pub async fn remove_managed_dns_for_domain(
    state: &AppState,
    base_domain: &str,
) -> Result<(), String> {
    let _guard = state.remote_access.lock_reconcile().await;
    remove_managed_dns_for_domain_locked(state, base_domain).await
}

/// Lock-held variant: returns the provider error so a domain DELETE/PUT can
/// abort with 502 before touching cert-manager or the domain store.
pub(crate) async fn remove_managed_dns_for_domain_locked(
    state: &AppState,
    base_domain: &str,
) -> Result<(), String> {
    let wanted = base_domain.trim().to_ascii_lowercase();
    let manager = &state.remote_access;
    let Some(previous) = manager.dns_state() else {
        return Ok(());
    };
    let live_matches = previous.base_domain.eq_ignore_ascii_case(&wanted);
    let pending = previous.pending_cleanup_list();
    let matching = pending
        .iter()
        .filter(|record| record.base_domain.eq_ignore_ascii_case(&wanted))
        .cloned()
        .collect::<Vec<_>>();
    if !live_matches && matching.is_empty() {
        return Ok(());
    }
    if live_matches {
        return remove_managed_dns_records_locked(state).await;
    }
    let Some(dns) = manager.management_dns() else {
        return Err("the managed DNS provider is unavailable".to_string());
    };
    let mut selected = DnsState::default().with_pending_cleanup(matching);
    let result = dns.delete_management_record(&mut selected).await;
    let failed_matching = selected.pending_cleanup_list();
    let mut remaining = failed_matching;
    remaining.extend(
        pending
            .into_iter()
            .filter(|record| !record.base_domain.eq_ignore_ascii_case(&wanted)),
    );
    let mut updated = previous.with_pending_cleanup(remaining);
    match result {
        Ok(()) => {
            manager.set_dns_state(Some(updated));
            Ok(())
        }
        Err(error) => {
            updated.status = "error".to_string();
            updated.error = error.clone();
            updated.updated_at = Some(Utc::now());
            manager.set_dns_state(Some(updated));
            Err(error)
        }
    }
}

/// Options for the API-rendered remote dashboard routes.
#[derive(Debug, Clone)]
struct RemoteRouteConfig {
    route_namespace: String,
    platform_namespace: String,
    ui_service: String,
    ui_port: i64,
    api_service: String,
    api_port: i64,
    authelia_service: String,
    authelia_port: i64,
    authelia_namespace: String,
    lan_cidrs: Vec<String>,
    netbird_cidrs: Vec<String>,
}

fn env_port(name: &str, default: i64) -> i64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse::<i64>().ok())
        .filter(|port| *port > 0)
        .unwrap_or(default)
}

fn remote_route_config() -> RemoteRouteConfig {
    let platform_namespace =
        std::env::var("NASLOS_NAMESPACE").unwrap_or_else(|_| "naslos".to_string());
    let lan_raw = std::env::var("REMOTE_ACCESS_LAN_CIDRS")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| std::env::var("EXPOSURE_LOCAL_ONLY_CIDR").ok())
        .unwrap_or_default();
    let netbird_raw = std::env::var("REMOTE_ACCESS_NETBIRD_CIDRS")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "100.64.0.0/10".to_string());
    RemoteRouteConfig {
        route_namespace: std::env::var("APPS_NAMESPACE")
            .unwrap_or_else(|_| "naslos-apps".to_string()),
        platform_namespace: platform_namespace.clone(),
        ui_service: std::env::var("REMOTE_ACCESS_UI_SERVICE")
            .unwrap_or_else(|_| "naslos-ui".to_string()),
        ui_port: env_port("REMOTE_ACCESS_UI_PORT", 80),
        api_service: std::env::var("REMOTE_ACCESS_API_SERVICE")
            .unwrap_or_else(|_| "naslos-api".to_string()),
        api_port: env_port("REMOTE_ACCESS_API_PORT", 8080),
        authelia_service: std::env::var("AUTHELIA_SERVICE")
            .unwrap_or_else(|_| "naslos-authelia".to_string()),
        authelia_port: env_port("AUTHELIA_PORT", 80),
        authelia_namespace: std::env::var("AUTHELIA_NAMESPACE").unwrap_or(platform_namespace),
        lan_cidrs: crate::routing::split_cidrs(&lan_raw),
        netbird_cidrs: crate::routing::split_cidrs(&netbird_raw),
    }
}

fn dashboard_spec(
    config: &RemoteRouteConfig,
    prefix: &str,
    host: &str,
    base_domain: &str,
    tls_secret: &str,
    allow_cidrs: Vec<String>,
) -> crate::routing::RemoteDashboardSpec {
    crate::routing::RemoteDashboardSpec {
        name_prefix: prefix.to_string(),
        host: host.to_string(),
        base_domain: base_domain.to_string(),
        route_namespace: config.route_namespace.clone(),
        platform_namespace: config.platform_namespace.clone(),
        tls_secret: tls_secret.to_string(),
        ui_service: config.ui_service.clone(),
        ui_port: config.ui_port,
        api_service: config.api_service.clone(),
        api_port: config.api_port,
        authelia_service: config.authelia_service.clone(),
        authelia_port: config.authelia_port,
        authelia_namespace: config.authelia_namespace.clone(),
        allow_cidrs,
        proxy_identity_middleware: crate::routing::PLATFORM_PROXY_IDENTITY_NAME.to_string(),
    }
}

async fn apply_route_objects(
    kube: &crate::kube::Client,
    objects: &[serde_json::Value],
) -> Result<(), String> {
    let mut errs = Vec::new();
    for object in objects {
        let kind = object
            .get("kind")
            .and_then(|v| v.as_str())
            .unwrap_or("object");
        let name = object
            .get("metadata")
            .and_then(|m| m.get("name"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if let Err(e) = kube.apply(object).await {
            errs.push(format!("applying {kind}/{name}: {e}"));
        }
    }
    if errs.is_empty() {
        Ok(())
    } else {
        Err(errs.join("; "))
    }
}

async fn delete_route_objects(
    kube: &crate::kube::Client,
    namespace: &str,
    prefix: &str,
) -> Result<(), String> {
    let mut errs = Vec::new();
    for name in crate::routing::remote_dashboard_route_names(prefix) {
        if let Err(e) = kube.delete("ingressroute", &name, namespace).await {
            errs.push(format!("deleting ingressroute/{name}: {e}"));
        }
    }
    for name in crate::routing::remote_dashboard_middleware_names(prefix) {
        if let Err(e) = kube.delete("middleware", &name, namespace).await {
            errs.push(format!("deleting middleware/{name}: {e}"));
        }
    }
    if errs.is_empty() {
        Ok(())
    } else {
        Err(errs.join("; "))
    }
}

/// Reconcile the `nas.<domain>` (managed) and raw-IP rescue dashboard routes.
async fn sync_remote_dashboard_routes(
    state: &AppState,
    enabled: bool,
    connected: bool,
    netbird_ip: Option<&str>,
) -> Result<(), String> {
    let manager = &state.remote_access;
    let config = remote_route_config();
    let domain = if enabled {
        managed_dns_domain(state)
    } else {
        None
    };
    let ip = if enabled && connected {
        valid_netbird_ipv4(netbird_ip)
    } else {
        None
    };

    let managed_spec = domain.as_ref().map(|domain| {
        let (base, host) = management_hostname(domain);
        let mut allow = config.lan_cidrs.clone();
        for cidr in &config.netbird_cidrs {
            if !allow.iter().any(|seen| seen == cidr) {
                allow.push(cidr.clone());
            }
        }
        dashboard_spec(
            &config,
            crate::routing::REMOTE_DASHBOARD_NAME_PREFIX,
            &host,
            &base,
            &domain.secret_name(),
            allow,
        )
    });
    let raw_spec = ip.as_ref().map(|ip| {
        dashboard_spec(
            &config,
            crate::routing::REMOTE_DASHBOARD_IP_NAME_PREFIX,
            ip,
            ip,
            "",
            config.netbird_cidrs.clone(),
        )
    });
    let key = serde_json::json!({
        "managed": managed_spec.as_ref().map(|spec| serde_json::json!({
            "host": spec.host, "base": spec.base_domain, "tls": spec.tls_secret,
            "allow": spec.allow_cidrs,
        })),
        "raw": raw_spec.as_ref().map(|spec| serde_json::json!({
            "host": spec.host, "allow": spec.allow_cidrs,
        })),
        "layout": {
            "routeNamespace": config.route_namespace,
            "platformNamespace": config.platform_namespace,
            "ui": [config.ui_service, config.ui_port],
            "api": [config.api_service, config.api_port],
            "authelia": [config.authelia_service, config.authelia_port, config.authelia_namespace],
        }
    })
    .to_string();
    if manager.route_key().as_deref() == Some(key.as_str()) && manager.route_error().is_none() {
        return Ok(());
    }
    let Some(kube) = state.kube.as_ref() else {
        return Ok(());
    };
    let mut errs = Vec::new();
    match &managed_spec {
        Some(spec) => match crate::routing::render_remote_dashboard(spec) {
            Ok(objects) => {
                if let Err(e) = apply_route_objects(kube.as_ref(), &objects).await {
                    errs.push(e);
                }
            }
            Err(e) => errs.push(format!("rendering the managed dashboard route: {e}")),
        },
        None => {
            if let Err(e) = delete_route_objects(
                kube.as_ref(),
                &config.route_namespace,
                crate::routing::REMOTE_DASHBOARD_NAME_PREFIX,
            )
            .await
            {
                errs.push(e);
            }
        }
    }
    match &raw_spec {
        Some(spec) => match crate::routing::render_remote_dashboard(spec) {
            Ok(objects) => {
                if let Err(e) = apply_route_objects(kube.as_ref(), &objects).await {
                    errs.push(e);
                }
            }
            Err(e) => errs.push(format!("rendering the raw-IP dashboard route: {e}")),
        },
        None => {
            if let Err(e) = delete_route_objects(
                kube.as_ref(),
                &config.route_namespace,
                crate::routing::REMOTE_DASHBOARD_IP_NAME_PREFIX,
            )
            .await
            {
                errs.push(e);
            }
        }
    }
    if errs.is_empty() {
        manager.record_route_success(key);
        Ok(())
    } else {
        Err(errs.join("; "))
    }
}

/// Reconcile certSAN in `machine.certSANs` for the selected managed domain
/// (same selection as DNS/status; FR-NB-07/09). Returns an error on patch
/// failure and leaves `managed_cert_san` unchanged so the next poll retries.
async fn reconcile_managed_cert_san(state: &AppState) -> Result<(), String> {
    let _config = state.remote_access.config_lock.lock().await;
    reconcile_managed_cert_san_locked(state).await
}

/// Lock-held (config lock) certSAN reconcile with a revert snapshot on patch
/// failure. Only a SAN this API actually added is claimed/removed; a
/// pre-existing SAN is observed but never taken over (review finding 6).
async fn reconcile_managed_cert_san_locked(state: &AppState) -> Result<(), String> {
    let manager = &state.remote_access;
    if !manager.node.configured() {
        return Ok(());
    }
    let enabled = state.node_settings.remote_access().enabled;
    let desired = if enabled {
        managed_nas_domain(state)
    } else {
        None
    };
    let current_managed = manager.managed_cert_san();
    let consistent = manager.cert_san_consistent(desired.as_deref());
    if consistent && manager.cert_san_error().is_none() && !manager.cert_san_verify_due() {
        return Ok(());
    }
    let raw = manager
        .node
        .machine_config()
        .await
        .map_err(|e| format!("reading the machine config for certSAN: {e}"))?;
    let cfg = MachineConfig::parse(&raw)
        .map_err(|e| format!("parsing the machine config for certSAN: {e}"))?;
    let running_hostname = manager.node.hostname().await;
    let previous_sans = cfg.cert_sans.clone();
    let mut sans = previous_sans.clone();
    let mut changed = false;
    if let Some(old) = current_managed.as_deref() {
        if desired.as_deref() != Some(old) {
            let before = sans.len();
            sans.retain(|san| !san.eq_ignore_ascii_case(old));
            if sans.len() != before {
                changed = true;
            }
        }
    }
    let mut new_managed = match (&current_managed, &desired) {
        (Some(old), Some(wanted)) if old.eq_ignore_ascii_case(wanted) => Some(old.clone()),
        _ => None,
    };
    if let Some(wanted) = desired.as_deref() {
        let covered = sans.iter().any(|san| san.eq_ignore_ascii_case(wanted))
            || cfg
                .hostname
                .as_ref()
                .is_some_and(|h| h.value.eq_ignore_ascii_case(wanted))
            || running_hostname
                .as_deref()
                .is_some_and(|h| h.trim().eq_ignore_ascii_case(wanted));
        if !covered {
            sans.push(wanted.to_string());
            changed = true;
            new_managed = Some(wanted.to_string());
        }
    } else {
        new_managed = None;
    }
    if changed {
        let patch = serde_json::to_string(&json!({ "machine": { "certSANs": sans } }))
            .map_err(|e| format!("encoding the certSAN patch: {e}"))?;
        if let Err(e) = manager.node.patch(&patch, MODE_LIVE).await {
            if let Ok(revert) =
                serde_json::to_string(&json!({ "machine": { "certSANs": previous_sans } }))
            {
                let _ = manager.node.patch(&revert, MODE_LIVE).await;
            }
            return Err(format!("patching the machine certSANs: {e}"));
        }
    }
    manager.mark_cert_san_reconciled(desired, new_managed);
    Ok(())
}

/// Sync the raw-IP exact host into Authelia, retrying on every reconcile until
/// a sync succeeds and surfacing failures in status (review finding 5).
async fn sync_raw_sso_host(state: &AppState) {
    let manager = &state.remote_access;
    if !manager.raw_sso_sync_pending() {
        return;
    }
    match crate::server::domains::sync_sso_state(state).await {
        Ok(()) => manager.commit_raw_sso_applied(),
        Err(e) => {
            tracing::warn!("syncing the raw-IP Authelia host failed: {e}");
            manager.set_raw_sso_error(Some(e));
        }
    }
}

/// The live remote-access snapshot for Private app exposure (FR-NB-14/16).
fn remote_exposure_context(
    state: &AppState,
    enabled: bool,
    connected: bool,
    netbird_ip: Option<&str>,
) -> crate::apps::RemoteExposure {
    let ip = if enabled && connected {
        valid_netbird_ipv4(netbird_ip)
    } else {
        None
    };
    crate::apps::RemoteExposure {
        known: true,
        connected: ip.is_some(),
        netbird_ip: ip,
        managed_domain: selected_managed_domain_base(&state.domains.list()),
    }
}

/// Reconcile Private app DNS records and routes from the live hook.
async fn reconcile_private_app_exposure(
    state: &Arc<AppState>,
    enabled: bool,
    connected: bool,
    netbird_ip: Option<&str>,
) {
    if let Some(apps) = &state.app_manager {
        let ctx = remote_exposure_context(state.as_ref(), enabled, connected, netbird_ip);
        apps.apply_remote_exposure(ctx).await;
    }
}

/// Reconcile DNS, dashboard routes, Authelia raw-IP host and certSAN.
async fn reconcile_remote_services_inner(
    state: &Arc<AppState>,
    enabled: bool,
    connected: bool,
    netbird_ip: Option<&str>,
) {
    reconcile_managed_dns_locked(state.as_ref(), enabled, connected, netbird_ip).await;
    reconcile_private_app_exposure(state, enabled, connected, netbird_ip).await;
    if let Err(e) =
        sync_remote_dashboard_routes(state.as_ref(), enabled, connected, netbird_ip).await
    {
        tracing::warn!("remote access route reconcile failed: {e}");
        state.remote_access.record_route_error(e);
    }
    // D8 rescue dashboard: give the current NetBird IP an exact Authelia
    // cookie/rule (IP host cookies and rules are supported) while connected.
    let raw_host = if enabled && connected {
        valid_netbird_ipv4(netbird_ip)
    } else {
        None
    };
    state.remote_access.set_raw_sso_desired(raw_host);
    sync_raw_sso_host(state.as_ref()).await;
    if let Err(e) = reconcile_managed_cert_san(state.as_ref()).await {
        tracing::warn!("remote access certSAN reconcile failed: {e}");
        state.remote_access.set_cert_san_error(Some(e));
    } else {
        state.remote_access.set_cert_san_error(None);
    }
}

/// Serialize every reconcile (poll, domain hook) under the reconcile lock and
/// re-read `settings.enabled` under that lock before writing anything.
async fn reconcile_remote_services(
    state: &Arc<AppState>,
    connected: bool,
    netbird_ip: Option<&str>,
) {
    // If `node-settings.json` failed to load, the defaults read as
    // `enabled: false`; reconciling from that would tear down live DNS,
    // routes, Authelia raw-IP SSO, certSANs and Private app exposure. Keep
    // the deployed state untouched until the store can be read again.
    if let Err(e) = state.node_settings.require_loaded() {
        tracing::warn!("remote access reconcile skipped because node settings are not loaded: {e}");
        return;
    }
    let _guard = state.remote_access.lock_reconcile().await;
    let enabled = state.node_settings.remote_access().enabled;
    reconcile_remote_services_inner(state, enabled, connected, netbird_ip).await;
}

/// Cleanup after DELETE (reconcile + config locks already held): remove the
/// owned DNS record, routes, raw-IP Authelia host and managed certSAN.
async fn cleanup_remote_services_after_disable(state: &Arc<AppState>) {
    let manager = &state.remote_access;
    if let Err(e) = remove_managed_dns_records_locked(state.as_ref()).await {
        tracing::warn!("removing NetBird DNS records failed: {e}");
    }
    if let Err(e) = sync_remote_dashboard_routes(state.as_ref(), false, false, None).await {
        tracing::warn!("removing NetBird dashboard routes failed: {e}");
        manager.record_route_error(e);
    }
    manager.set_raw_sso_desired(None);
    sync_raw_sso_host(state.as_ref()).await;
    if let Err(e) = reconcile_managed_cert_san_locked(state.as_ref()).await {
        tracing::warn!("removing the managed certSAN failed: {e}");
        manager.set_cert_san_error(Some(e));
    } else {
        manager.set_cert_san_error(None);
    }
    reconcile_private_app_exposure(state, false, false, None).await;
}

/// Reconcile DNS/routes/certSAN after a domain change (called by the domain
/// handlers after releasing their own reconcile lock).
pub async fn reconcile_now(state: &Arc<AppState>) {
    let manager = &state.remote_access;
    if !manager.node.configured() {
        return;
    }
    let Ok(live) = read_live(manager.node.as_ref()).await else {
        return;
    };
    reconcile_remote_services(state, live.connected, live.netbird_ip.as_deref()).await;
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

fn bounded_poll_seconds(raw: Option<&str>) -> u64 {
    raw.and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_POLL_SECONDS)
        .clamp(MIN_POLL_SECONDS, MAX_POLL_SECONDS)
}

fn poll_interval() -> Duration {
    let raw = std::env::var("REMOTE_ACCESS_POLL_SECONDS").ok();
    Duration::from_secs(bounded_poll_seconds(raw.as_deref()))
}

fn new_id() -> String {
    let mut bytes = [0u8; 8];
    if getrandom::fill(&mut bytes).is_ok() {
        return bytes.iter().map(|b| format!("{b:02x}")).collect();
    }
    format!("{:x}", Utc::now().timestamp_nanos_opt().unwrap_or_default())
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
    let token = manager.observation_token();
    let live = read_live(manager.node.as_ref())
        .await
        .map_err(ApiError::backend)?;
    let now = Utc::now();
    manager.record_poll(now);
    let settings = state.node_settings.remote_access();
    if let Some(transition) = manager.observe_if_current(token, settings.enabled, live.connected) {
        if settings.enabled {
            spawn_alert(state, transition);
        }
    }
    let setup_key_pending = manager.keys.pending().await;
    let cleanup_failed = manager
        .pending_record()
        .is_some_and(|record| record.phase == Phase::Failed);
    let managed = managed_dns_domain(state);
    let managed_domain = managed
        .as_ref()
        .map(|d| d.base_domain.trim().to_ascii_lowercase());
    let management_hostname = managed.as_ref().map(|d| management_hostname(d).1);
    let rescue_dashboard_url = if settings.enabled && live.connected {
        live.netbird_ip.as_ref().map(|ip| format!("https://{ip}"))
    } else {
        None
    };
    let dashboard_url = if settings.enabled && live.connected {
        management_hostname
            .as_ref()
            .map(|host| format!("https://{host}"))
            .or_else(|| rescue_dashboard_url.clone())
    } else {
        None
    };
    Ok(StatusView {
        enabled: settings.enabled,
        management_url: settings.management_url,
        service_state: live.service_state,
        netbird_ip: live.netbird_ip,
        connected: live.connected,
        last_apply: settings.last_apply,
        last_poll: manager.last_poll(),
        setup_key_pending,
        cleanup_failed,
        managed_domain,
        management_hostname,
        dashboard_url,
        rescue_dashboard_url,
        management_dns: manager.dns_state(),
        management_route_error: manager.route_error(),
        management_cert_san_error: manager.cert_san_error(),
        management_authelia_error: manager.raw_sso_error(),
    })
}

async fn revert_to_previous(state: &Arc<AppState>, record: &ChangeRecord) -> Result<(), String> {
    let manager = &state.remote_access;
    let mut record = record.clone();
    let mut errors = Vec::new();

    if !record.replace_done {
        match strip_setup_key_from_config(&record.previous_config) {
            Ok(snapshot) => match manager.node.replace(&snapshot, MODE_LIVE).await {
                Ok(()) => {
                    match manager.update_pending(&record.id, |pending| pending.replace_done = true)
                    {
                        Some(updated) => record = updated,
                        None => errors.push("pending record changed during revert".to_string()),
                    }
                }
                Err(e) => errors.push(format!("restoring the previous machine config: {e}")),
            },
            Err(e) => errors.push(format!("refusing to restore a key-bearing snapshot: {e}")),
        }
    }
    if !record.purge_done {
        match manager.keys.purge().await {
            Ok(()) => {
                match manager.update_pending(&record.id, |pending| pending.purge_done = true) {
                    Some(updated) => record = updated,
                    None => errors.push("pending record changed during revert".to_string()),
                }
            }
            Err(e) => errors.push(format!("purging the NetBird setup key: {e}")),
        }
    }
    if !record.settings_done {
        match state
            .node_settings
            .update_remote_access(record.previous_settings.clone())
        {
            Ok(()) => {
                match manager.update_pending(&record.id, |pending| pending.settings_done = true) {
                    Some(updated) => record = updated,
                    None => errors.push("pending record changed during revert".to_string()),
                }
            }
            Err(e) => errors.push(format!("restoring node settings: {e}")),
        }
    }
    if errors.is_empty() && record.replace_done && record.purge_done && record.settings_done {
        manager.set_managed_cert_san(record.previous_managed_cert_san.clone());
        manager.set_pending(None);
        Ok(())
    } else {
        if errors.is_empty() {
            errors.push("pending record changed during revert".to_string());
        }
        Err(errors.join("; "))
    }
}

fn note_cleanup_failure(state: &Arc<AppState>, id: &str, error: &str) {
    let manager = &state.remote_access;
    match manager.record_failure(id, error) {
        Some((updated, true)) => {
            tracing::error!(
                "NetBird cleanup failed terminally after {} attempts: {}",
                updated.attempts,
                truncate_error(error)
            );
            let message = updated.last_error.as_deref().unwrap_or(error);
            spawn_cleanup_failed_alert(state, message, updated.attempts);
        }
        Some((updated, false)) => {
            tracing::warn!(
                "NetBird cleanup failed on attempt {} (backoff {}s): {}",
                updated.attempts,
                cleanup_backoff_seconds(updated.attempts),
                truncate_error(error)
            );
        }
        None => {}
    }
}

async fn revert_after_failure(state: &Arc<AppState>, record: &ChangeRecord) {
    let manager = &state.remote_access;
    let Some(record) = manager.transition(&record.id, Phase::Reverting, None) else {
        return;
    };
    if let Err(e) = revert_to_previous(state, &record).await {
        note_cleanup_failure(state, &record.id, &e);
    }
}

async fn finalize_record(state: &Arc<AppState>, record: &ChangeRecord) -> Result<(), String> {
    let manager = &state.remote_access;
    let mut record = record.clone();
    let mut errors = Vec::new();
    if !record.purge_done {
        match manager.keys.purge().await {
            Ok(()) => {
                match manager.update_pending(&record.id, |pending| pending.purge_done = true) {
                    Some(updated) => record = updated,
                    None => errors.push("pending record changed during finalize".to_string()),
                }
            }
            Err(e) => errors.push(format!("purging the NetBird setup key: {e}")),
        }
    }
    if !record.settings_done {
        let settings = RemoteAccessSettings {
            management_url: record.management_url.clone(),
            enabled: true,
            last_apply: Some(record.applied_at),
        };
        match state.node_settings.update_remote_access(settings) {
            Ok(()) => {
                match manager.update_pending(&record.id, |pending| pending.settings_done = true) {
                    Some(updated) => record = updated,
                    None => errors.push("pending record changed during finalize".to_string()),
                }
            }
            Err(e) => errors.push(format!("recording the NetBird apply: {e}")),
        }
    }
    if errors.is_empty() && record.purge_done && record.settings_done {
        Ok(())
    } else {
        if errors.is_empty() {
            errors.push("pending record changed during finalize".to_string());
        }
        Err(errors.join("; "))
    }
}

async fn finish_finalizing(state: &Arc<AppState>, record: &ChangeRecord) {
    if let Err(e) = finalize_record(state, record).await {
        note_cleanup_failure(state, &record.id, &e);
        return;
    }
    // Always give the extension service a full settle window before trusting
    // a connected observation: an immediate read can still see the
    // pre-restart service.
    state.remote_access.transition_settling(&record.id);
}

/// `PUT /api/remote-access/netbird`.
pub async fn put(state: &Arc<AppState>, request: PutRequest) -> Result<StatusView, ApiError> {
    let PutRequest {
        setup_key,
        management_url: requested_url,
        allow_private_management_url,
    } = request;
    let key = SetupKey(setup_key);
    validate_setup_key(key.expose()).map_err(ApiError::bad_request)?;
    state
        .node_settings
        .require_loaded()
        .map_err(ApiError::internal)?;
    let management_url = match requested_url
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        Some(raw) => validate_management_url(raw, allow_private_management_url)
            .await
            .map_err(ApiError::bad_request)?,
        None => DEFAULT_MANAGEMENT_URL.to_string(),
    };
    let manager = state.remote_access.clone();
    let _operation = manager.lock_operation().await;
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
    if state.network.pending_view().is_some() {
        return Err(ApiError::conflict(
            "a network change is pending; wait for it to finish before changing remote access",
        ));
    }
    if let Some(existing) = manager.pending_record() {
        if existing.phase == Phase::Failed {
            return Err(ApiError::conflict(
                "a previous remote access cleanup failed; DELETE /api/remote-access/netbird clears it",
            ));
        }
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
    let snapshot = strip_setup_key_from_config(&raw).map_err(ApiError::backend)?;
    let existing = has_netbird_extension(&raw);
    let running_hostname = manager.node.hostname().await;
    let managed_hostname = managed_nas_domain(state);
    let cert_patch = managed_hostname
        .as_deref()
        .and_then(|domain| cert_san_patch(&cfg, running_hostname.as_deref(), domain));
    let previous_managed_cert_san = manager.managed_cert_san();

    let previous_settings = state.node_settings.remote_access();
    let now = Utc::now();
    let record = ChangeRecord {
        id: new_id(),
        phase: Phase::Applying,
        management_url: management_url.clone(),
        previous_settings: previous_settings.clone(),
        previous_config: snapshot,
        previous_cert_sans: cfg.cert_sans.clone(),
        previous_managed_cert_san,
        applied_at: now,
        deadline: now + chrono::Duration::seconds(VERIFY_WINDOW_SECONDS),
        settle_ready_at: None,
        replace_done: false,
        purge_done: false,
        settings_done: false,
        attempts: 0,
        retry_at: None,
        last_error: None,
    };
    // Persist the sanitized snapshot before writing the Secret or touching the
    // node so a crash mid-apply can always revert and purge.
    manager.set_pending(Some(record.clone()));
    if let Err(e) = manager.keys.store(key.expose()).await {
        manager.set_pending(None);
        return Err(ApiError::backend(key.redact(&e)));
    }

    let apply_patch = match apply_document(existing, key.expose(), &management_url) {
        Ok(patch) => ZeroizingString(patch),
        Err(e) => {
            revert_after_failure(state, &record).await;
            return Err(ApiError::internal(key.redact(&e)));
        }
    };
    if let Some(patch) = cert_patch.as_deref() {
        if let Err(e) = manager.node.patch(patch, MODE_LIVE).await {
            let message = key.redact(&e);
            drop(apply_patch);
            revert_after_failure(state, &record).await;
            return Err(ApiError::backend(format!(
                "applying the certificate SAN update: {message}"
            )));
        }
        if let Some(host) = managed_hostname.clone() {
            manager.set_managed_cert_san(Some(host));
        }
    }
    let apply_result = manager.node.patch(&apply_patch, MODE_TRY).await;
    drop(apply_patch);
    if let Err(e) = apply_result {
        let message = key.redact(&e);
        revert_after_failure(state, &record).await;
        return Err(ApiError::backend(format!(
            "applying the NetBird configuration: {message}"
        )));
    }
    let applied_at = Utc::now();
    let Some(verifying) = manager.transition_verifying(
        &record.id,
        applied_at,
        applied_at + chrono::Duration::seconds(VERIFY_WINDOW_SECONDS),
    ) else {
        return Err(ApiError::internal(
            "remote access state changed unexpectedly",
        ));
    };

    let settings = RemoteAccessSettings {
        management_url,
        enabled: true,
        last_apply: Some(applied_at),
    };
    if let Err(e) = state.node_settings.update_remote_access(settings) {
        revert_after_failure(state, &verifying).await;
        return Err(ApiError::internal(format!(
            "saving node settings: {}",
            key.redact(&e)
        )));
    }
    status(state).await
}

async fn delete_rollback_failure(
    state: &Arc<AppState>,
    snapshot: &str,
    previous_settings: RemoteAccessSettings,
    had_record: Option<ChangeRecord>,
    status: u16,
    original: String,
) -> ApiError {
    let manager = &state.remote_access;
    match manager.node.replace(snapshot, MODE_LIVE).await {
        Ok(()) => {
            // Only a terminal Failed record is force-cleared. Retryable
            // Finalizing/Reverting records keep their budget and stages so
            // the watchdog finishes the cleanup.
            if had_record
                .as_ref()
                .is_some_and(|record| record.phase == Phase::Failed)
            {
                manager.set_pending(None);
            }
            ApiError {
                status,
                message: original,
            }
        }
        Err(rollback_error) => {
            match had_record {
                Some(record) if record.phase == Phase::Failed => {
                    // A Failed record is the terminal escape hatch: surface
                    // both errors but never create another stuck record.
                    manager.set_pending(None);
                }
                Some(record) => {
                    // Keep the existing record's target, stage flags and
                    // attempt budget; count the failed rollback against it
                    // and leave it retryable.
                    let message = format!("DELETE rollback failed: {rollback_error}");
                    note_cleanup_failure(state, &record.id, &message);
                }
                None => {
                    let now = Utc::now();
                    manager.set_pending(Some(ChangeRecord {
                        id: new_id(),
                        phase: Phase::Reverting,
                        management_url: previous_settings.management_url.clone(),
                        previous_settings,
                        previous_config: snapshot.to_string(),
                        previous_cert_sans: Vec::new(),
                        previous_managed_cert_san: manager.managed_cert_san(),
                        applied_at: now,
                        deadline: now,
                        settle_ready_at: None,
                        replace_done: false,
                        purge_done: false,
                        settings_done: false,
                        attempts: 0,
                        retry_at: None,
                        last_error: Some(truncate_error(&format!(
                            "DELETE rollback failed: {rollback_error}"
                        ))),
                    }));
                }
            }
            ApiError {
                status,
                message: format!(
                    "{original}; restoring the previous configuration failed: {rollback_error}"
                ),
            }
        }
    }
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
    let _operation = manager.lock_operation().await;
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
    if state.network.pending_view().is_some() {
        return Err(ApiError::conflict(
            "a network change is pending; wait for it to finish before changing remote access",
        ));
    }
    let raw = manager
        .node
        .machine_config()
        .await
        .map_err(|e| ApiError::unavailable(format!("reading the machine config: {e}")))?;
    // Never restore a key-bearing document after a purge or settings failure.
    let snapshot = strip_setup_key_from_config(&raw).map_err(ApiError::backend)?;
    let previous_settings = state.node_settings.remote_access();
    let had_record = manager.pending_record();
    if has_netbird_extension(&raw) {
        let delete_patch = delete_document().map_err(ApiError::internal)?;
        if let Err(e) = manager.node.patch(&delete_patch, MODE_LIVE).await {
            let message = format!("removing the NetBird configuration: {e}");
            return Err(delete_rollback_failure(
                state,
                &snapshot,
                previous_settings,
                had_record,
                502,
                message,
            )
            .await);
        }
    }
    if let Err(e) = manager.keys.purge().await {
        let message = format!("purging the NetBird setup key: {e}");
        return Err(delete_rollback_failure(
            state,
            &snapshot,
            previous_settings,
            had_record,
            502,
            message,
        )
        .await);
    }
    if let Err(e) = state
        .node_settings
        .update_remote_access(RemoteAccessSettings::default())
    {
        let message = format!("clearing node settings: {e}");
        return Err(delete_rollback_failure(
            state,
            &snapshot,
            previous_settings,
            had_record,
            500,
            message,
        )
        .await);
    }
    manager.set_pending(None);
    manager.observe(false, false);
    cleanup_remote_services_after_disable(state).await;
    status(state).await
}

/// Retry or complete a pending guarded apply. Called by the watchdog loop and
/// by tests; there is no timer inside this module.
pub async fn advance_pending(state: &Arc<AppState>) {
    let manager = state.remote_access.clone();
    let Some(snapshot) = manager.pending_record() else {
        return;
    };
    match snapshot.phase {
        Phase::Applying => {
            let _guards = manager.lock_operation().await;
            let Some(current) = manager.pending_record() else {
                return;
            };
            if current.id != snapshot.id || current.phase != Phase::Applying {
                return;
            }
            revert_after_failure(state, &current).await;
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
                let _guards = manager.lock_operation().await;
                let Some(current) = manager.pending_record() else {
                    return;
                };
                if current.id != snapshot.id || current.phase != Phase::Verifying {
                    return;
                }
                match replacement_document(&current.management_url) {
                    Ok(patch) => match manager.node.patch(&patch, MODE_LIVE).await {
                        Ok(()) => {
                            let Some(finalizing) =
                                manager.transition(&current.id, Phase::Finalizing, None)
                            else {
                                return;
                            };
                            finish_finalizing(state, &finalizing).await;
                        }
                        Err(e) => {
                            tracing::warn!("replacing the NetBird document failed: {e}");
                            revert_after_failure(state, &current).await;
                        }
                    },
                    Err(e) => {
                        tracing::warn!("building the NetBird replacement failed: {e}");
                        revert_after_failure(state, &current).await;
                    }
                }
            } else if Utc::now() >= snapshot.deadline {
                let _guards = manager.lock_operation().await;
                let Some(current) = manager.pending_record() else {
                    return;
                };
                if current.id != snapshot.id || current.phase != Phase::Verifying {
                    return;
                }
                revert_after_failure(state, &current).await;
            }
        }
        Phase::Finalizing => {
            let _guards = manager.lock_operation().await;
            let Some(current) = manager.pending_record() else {
                return;
            };
            if current.id != snapshot.id || current.phase != Phase::Finalizing {
                return;
            }
            if current.retry_at.is_some_and(|at| Utc::now() < at) {
                return;
            }
            finish_finalizing(state, &current).await;
        }
        Phase::Settling => {
            let now = Utc::now();
            let live = read_live(manager.node.as_ref()).await.ok();
            let observed_connected = live.as_ref().map(|live| live.connected);
            let ready_at = snapshot.settle_ready_at.unwrap_or(snapshot.deadline);
            let connected_after_min = now >= ready_at && observed_connected == Some(true);
            let expired = now >= snapshot.deadline;
            if connected_after_min || expired {
                let _guards = manager.lock_operation().await;
                let Some(current) = manager.pending_record() else {
                    return;
                };
                if current.id == snapshot.id && current.phase == Phase::Settling {
                    if let Some(transition) = manager.complete_settle(observed_connected) {
                        spawn_alert(state, transition);
                    }
                }
            }
        }
        Phase::Reverting => {
            let _guards = manager.lock_operation().await;
            let Some(current) = manager.pending_record() else {
                return;
            };
            if current.id != snapshot.id || current.phase != Phase::Reverting {
                return;
            }
            if current.retry_at.is_some_and(|at| Utc::now() < at) {
                return;
            }
            if let Err(e) = revert_to_previous(state, &current).await {
                note_cleanup_failure(state, &current.id, &e);
            }
        }
        Phase::Failed => {}
    }
}

async fn poll_once(state: &Arc<AppState>) {
    if let Err(e) = state.node_settings.require_loaded() {
        tracing::warn!("remote access poll skipped because node settings are not loaded: {e}");
        return;
    }
    let manager = &state.remote_access;
    if !manager.node.configured() {
        return;
    }
    let settings = state.node_settings.remote_access();
    let token = manager.observation_token();
    if let Ok(live) = read_live(manager.node.as_ref()).await {
        manager.record_poll(Utc::now());
        if let Some(transition) =
            manager.observe_if_current(token, settings.enabled, live.connected)
        {
            if settings.enabled {
                spawn_alert(state, transition);
            }
        }
        reconcile_remote_services(state, live.connected, live.netbird_ip.as_deref()).await;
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
    let mut settings_warning_logged = false;
    loop {
        // Never reconcile or advance from defaults when node settings failed
        // to load: the default `enabled: false` would tear down the live
        // deployment.
        if let Err(e) = state.node_settings.require_loaded() {
            if !settings_warning_logged {
                tracing::warn!(
                    "remote access watchdog paused because node settings are not loaded: {e}"
                );
                settings_warning_logged = true;
            }
            tokio::time::sleep(WATCHDOG_TICK).await;
            continue;
        }
        settings_warning_logged = false;
        advance_pending(&state).await;
        let due = last_poll.is_none_or(|at| at.elapsed() >= poll_every);
        if due {
            if state.node_settings.remote_access().enabled {
                poll_once(&state).await;
            } else if !state.remote_access.pending() {
                state.remote_access.observe(false, false);
                reconcile_remote_services(&state, false, None).await;
            }
            last_poll = Some(tokio::time::Instant::now());
        }
        tokio::time::sleep(WATCHDOG_TICK).await;
    }
}

#[cfg(test)]
#[path = "remote_access_tests.rs"]
mod tests;
