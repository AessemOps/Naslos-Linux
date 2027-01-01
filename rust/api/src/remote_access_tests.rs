use super::*;
use crate::certs::Domain;
use crate::node_settings::{RemoteAccessSettings, Store as SettingsStore};
use crate::state::AppState;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex as StdMutex;

const KEY: &str = "A1b2-c3_d4.e5+f6/g7=h8~";

const MACHINE_CONFIG: &str = r#"apiVersion: v1alpha1
kind: HostnameConfig
auto: stable
---
machine:
  certSANs:
    - 10.0.0.9
"#;

const NETBIRD_DOC: &str = "apiVersion: v1\nkind: ExtensionServiceConfig\nname: netbird\nenvironment:\n  - NB_LOG_LEVEL=info\n";

#[derive(Default)]
struct FakeNodeState {
    config: String,
    services: Vec<Value>,
    addresses: Vec<Value>,
    hostname: Option<String>,
}

#[derive(Debug, Clone)]
struct PatchCall {
    patch: String,
    mode: String,
}

struct FakeNode {
    state: StdMutex<FakeNodeState>,
    patches: StdMutex<Vec<PatchCall>>,
    replaced: StdMutex<Vec<(String, String)>>,
    fail_any: AtomicBool,
    fail_replace: AtomicBool,
    fail_services: AtomicBool,
    fail_addresses: AtomicBool,
    fail_mode: StdMutex<Option<String>>,
    fail_text: StdMutex<String>,
    block_mode: StdMutex<Option<String>>,
    block_started: tokio::sync::Notify,
    block_release: tokio::sync::Notify,
    drop_live_on_patch: StdMutex<Option<String>>,
    addresses_calls: AtomicUsize,
}

impl FakeNode {
    fn new(config: &str) -> Arc<Self> {
        Arc::new(Self {
            state: StdMutex::new(FakeNodeState {
                config: config.to_string(),
                services: Vec::new(),
                addresses: Vec::new(),
                hostname: None,
            }),
            patches: StdMutex::new(Vec::new()),
            replaced: StdMutex::new(Vec::new()),
            fail_any: AtomicBool::new(false),
            fail_replace: AtomicBool::new(false),
            fail_services: AtomicBool::new(false),
            fail_addresses: AtomicBool::new(false),
            fail_mode: StdMutex::new(None),
            fail_text: StdMutex::new("simulated patch failure".to_string()),
            block_mode: StdMutex::new(None),
            block_started: tokio::sync::Notify::new(),
            block_release: tokio::sync::Notify::new(),
            drop_live_on_patch: StdMutex::new(None),
            addresses_calls: AtomicUsize::new(0),
        })
    }

    fn block_mode(&self, mode: &str) {
        *self.block_mode.lock().unwrap() = Some(mode.to_string());
    }

    fn release_patch(&self) {
        self.block_mode.lock().unwrap().take();
        self.block_release.notify_one();
    }

    async fn wait_patch_started(&self) {
        self.block_started.notified().await;
    }

    fn drop_live_on_patch(&self, needle: &str) {
        *self.drop_live_on_patch.lock().unwrap() = Some(needle.to_string());
    }

    fn addresses_calls(&self) -> usize {
        self.addresses_calls.load(Ordering::SeqCst)
    }

    fn set_live(&self, services: Vec<Value>, addresses: Vec<Value>) {
        let mut state = self.state.lock().unwrap();
        state.services = services;
        state.addresses = addresses;
    }

    fn set_config(&self, config: &str) {
        self.state.lock().unwrap().config = config.to_string();
    }

    fn set_hostname(&self, hostname: &str) {
        self.state.lock().unwrap().hostname = Some(hostname.to_string());
    }

    fn fail_mode(&self, mode: &str) {
        *self.fail_mode.lock().unwrap() = Some(mode.to_string());
    }

    fn set_fail_text(&self, text: &str) {
        *self.fail_text.lock().unwrap() = text.to_string();
    }

    fn set_fail_replace(&self, fail: bool) {
        self.fail_replace.store(fail, Ordering::SeqCst);
    }

    fn set_fail_services(&self, fail: bool) {
        self.fail_services.store(fail, Ordering::SeqCst);
    }

    fn set_fail_addresses(&self, fail: bool) {
        self.fail_addresses.store(fail, Ordering::SeqCst);
    }

    fn patches(&self) -> Vec<PatchCall> {
        self.patches.lock().unwrap().clone()
    }

    fn replaced(&self) -> Vec<(String, String)> {
        self.replaced.lock().unwrap().clone()
    }
}

#[async_trait]
impl Node for FakeNode {
    async fn machine_config(&self) -> Result<String, String> {
        Ok(self.state.lock().unwrap().config.clone())
    }
    async fn patch(&self, patch: &str, mode: &str) -> Result<(), String> {
        self.patches.lock().unwrap().push(PatchCall {
            patch: patch.to_string(),
            mode: mode.to_string(),
        });
        let blocks = self
            .block_mode
            .lock()
            .unwrap()
            .as_deref()
            .is_some_and(|m| m == mode);
        if blocks {
            self.block_started.notify_one();
            self.block_release.notified().await;
        }
        let mode_fails = self
            .fail_mode
            .lock()
            .unwrap()
            .as_deref()
            .is_some_and(|m| m == mode);
        if self.fail_any.load(Ordering::SeqCst) || mode_fails {
            return Err(self.fail_text.lock().unwrap().clone());
        }
        let drop_live = self
            .drop_live_on_patch
            .lock()
            .unwrap()
            .as_deref()
            .is_some_and(|needle| patch.contains(needle));
        if drop_live {
            let mut state = self.state.lock().unwrap();
            state.services = Vec::new();
            state.addresses = Vec::new();
        }
        if let Ok(value) = serde_json::from_str::<Value>(patch) {
            if let Some(sans) = value["machine"]["certSANs"].as_array() {
                let mut config = String::from(
                    "apiVersion: v1alpha1\nkind: HostnameConfig\nauto: stable\n---\nmachine:\n  certSANs:\n",
                );
                for san in sans {
                    if let Some(san) = san.as_str() {
                        config.push_str(&format!("    - {san}\n"));
                    }
                }
                self.state.lock().unwrap().config = config;
            }
        }
        Ok(())
    }
    async fn replace(&self, config: &str, mode: &str) -> Result<(), String> {
        let blocks = self
            .block_mode
            .lock()
            .unwrap()
            .as_deref()
            .is_some_and(|m| m == "replace");
        if blocks {
            self.block_started.notify_one();
            self.block_release.notified().await;
        }
        if self.fail_replace.load(Ordering::SeqCst) {
            return Err("simulated replace failure".into());
        }
        self.replaced
            .lock()
            .unwrap()
            .push((config.to_string(), mode.to_string()));
        self.state.lock().unwrap().config = config.to_string();
        Ok(())
    }
    async fn addresses(&self) -> Result<Vec<Value>, String> {
        self.addresses_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_addresses.load(Ordering::SeqCst) {
            return Err("simulated addresses read failure".into());
        }
        Ok(self.state.lock().unwrap().addresses.clone())
    }
    async fn services(&self) -> Result<Vec<Value>, String> {
        if self.fail_services.load(Ordering::SeqCst) {
            return Err("simulated services read failure".into());
        }
        Ok(self.state.lock().unwrap().services.clone())
    }
    async fn hostname(&self) -> Option<String> {
        self.state.lock().unwrap().hostname.clone()
    }
}

#[derive(Default)]
struct FakeKeys {
    key: StdMutex<Option<String>>,
    fail_store: AtomicBool,
    fail_purge: AtomicBool,
    purges: AtomicUsize,
}

impl FakeKeys {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    fn key(&self) -> Option<String> {
        self.key.lock().unwrap().clone()
    }
    fn set_fail_purge(&self, fail: bool) {
        self.fail_purge.store(fail, Ordering::SeqCst);
    }
    fn set_key(&self, key: &str) {
        *self.key.lock().unwrap() = Some(key.to_string());
    }
    fn purges(&self) -> usize {
        self.purges.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl KeyStore for FakeKeys {
    async fn store(&self, key: &str) -> Result<(), String> {
        if self.fail_store.load(Ordering::SeqCst) {
            return Err("simulated secret write failure".into());
        }
        *self.key.lock().unwrap() = Some(key.to_string());
        Ok(())
    }
    async fn purge(&self) -> Result<(), String> {
        self.purges.fetch_add(1, Ordering::SeqCst);
        if self.fail_purge.load(Ordering::SeqCst) {
            return Err("simulated secret purge failure".into());
        }
        *self.key.lock().unwrap() = None;
        Ok(())
    }
    async fn pending(&self) -> bool {
        self.key.lock().unwrap().is_some()
    }
}

const NETWORK_CONFIG: &str = r#"apiVersion: v1alpha1
kind: LinkConfig
name: eth0
mtu: 1500
---
apiVersion: v1alpha1
kind: DHCPv4Config
name: eth0
---
apiVersion: v1alpha1
kind: ResolverConfig
hostDNS:
  enabled: true
  forwardKubeDNSToHost: false
---
machine:
  certSANs:
    - 10.0.0.99
"#;

struct FakeNetworkNode {
    config: StdMutex<String>,
    patches: StdMutex<Vec<String>>,
    machine_config_calls: AtomicUsize,
}

impl FakeNetworkNode {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            config: StdMutex::new(NETWORK_CONFIG.to_string()),
            patches: StdMutex::new(Vec::new()),
            machine_config_calls: AtomicUsize::new(0),
        })
    }
    fn machine_config_calls(&self) -> usize {
        self.machine_config_calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl crate::network::Node for FakeNetworkNode {
    async fn machine_config(&self) -> Result<String, String> {
        self.machine_config_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.config.lock().unwrap().clone())
    }
    async fn probe_config(&self, _endpoint: Option<&str>) -> Result<String, String> {
        Ok(self.config.lock().unwrap().clone())
    }
    async fn physical_links(&self) -> Result<Vec<String>, String> {
        Ok(vec!["eth0".to_string()])
    }
    async fn primary_ip(&self) -> Option<String> {
        Some("10.0.0.20".to_string())
    }
    async fn patch(&self, _endpoint: Option<&str>, patch: &str, _mode: &str) -> Result<(), String> {
        self.patches.lock().unwrap().push(patch.to_string());
        Ok(())
    }
    async fn replace(
        &self,
        _endpoint: Option<&str>,
        config: &str,
        _mode: &str,
    ) -> Result<(), String> {
        *self.config.lock().unwrap() = config.to_string();
        Ok(())
    }
    async fn restart_cilium(&self) -> Result<(), String> {
        Ok(())
    }
}

fn state_with(node: Arc<FakeNode>, keys: Arc<FakeKeys>) -> Arc<AppState> {
    state_with_path(node, keys, "")
}

fn state_with_path(node: Arc<FakeNode>, keys: Arc<FakeKeys>, path: &str) -> Arc<AppState> {
    let mut state = AppState::for_test("test-secret");
    state.node_settings = Arc::new(SettingsStore::new(""));
    state.remote_access = Manager::new(node, keys, path);
    Arc::new(state)
}

fn make_settle_ready(state: &AppState) {
    let mut runtime = state.remote_access.runtime.lock().unwrap();
    if let Some(record) = runtime.pending.as_mut() {
        if record.phase == Phase::Settling {
            record.settle_ready_at = Some(Utc::now() - chrono::Duration::seconds(1));
        }
    }
}

fn make_settle_expired(state: &AppState) {
    let mut runtime = state.remote_access.runtime.lock().unwrap();
    if let Some(record) = runtime.pending.as_mut() {
        if record.phase == Phase::Settling {
            record.deadline = Utc::now() - chrono::Duration::seconds(1);
        }
    }
}

fn make_retry_due(state: &AppState) {
    let mut runtime = state.remote_access.runtime.lock().unwrap();
    if let Some(record) = runtime.pending.as_mut() {
        if record.retry_at.is_some() {
            record.retry_at = Some(Utc::now() - chrono::Duration::seconds(1));
        }
    }
}

fn add_managed_domain(state: &AppState, base: &str) {
    state
        .domains
        .upsert(Domain {
            base_domain: base.to_string(),
            dns_provider: "ovh".to_string(),
            sso: true,
            primary: true,
            ..Default::default()
        })
        .unwrap();
}

fn add_dns_domain(state: &AppState, base: &str) {
    state
        .domains
        .upsert(Domain {
            base_domain: base.to_string(),
            dns_provider: "ovh".to_string(),
            credentials_secret: "creds".to_string(),
            sso: true,
            primary: true,
            ..Default::default()
        })
        .unwrap();
}

fn runnable_services() -> Vec<Value> {
    vec![json!({
        "metadata": { "id": SERVICE_ID },
        "spec": { "running": true, "healthy": true, "unknown": false }
    })]
}

fn stopped_services() -> Vec<Value> {
    vec![json!({
        "metadata": { "id": SERVICE_ID },
        "spec": { "running": false, "healthy": false, "unknown": true }
    })]
}

fn wt0_addresses() -> Vec<Value> {
    vec![json!({
        "metadata": { "id": "wt0" },
        "spec": { "linkName": "wt0", "address": "100.64.7.9/16" }
    })]
}

fn yaml_docs(raw: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for doc in serde_yaml::Deserializer::from_str(raw) {
        let value = serde_yaml::Value::deserialize(doc).unwrap();
        out.push(serde_json::to_value(value).unwrap());
    }
    out
}

fn put_request(key: &str, url: Option<&str>, allow_private: bool) -> PutRequest {
    PutRequest {
        setup_key: key.to_string(),
        management_url: url.map(str::to_string),
        allow_private_management_url: allow_private,
    }
}

fn set_deadline_in_past(state: &AppState) {
    let mut runtime = state.remote_access.runtime.lock().unwrap();
    let record = runtime.pending.as_mut().expect("a pending change");
    record.deadline = Utc::now() - chrono::Duration::seconds(1);
}

#[test]
fn setup_key_validation_bounds_and_charset_without_echoing_the_key() {
    assert_eq!(validate_setup_key("").unwrap_err(), "setupKey is required");
    let long = "a".repeat(MAX_SETUP_KEY_LEN + 1);
    assert!(validate_setup_key(&long).unwrap_err().contains("too long"));
    for bad in [
        "has space",
        "line\nbreak",
        "semi;colon",
        "dollar$key",
        "quote\"key",
    ] {
        let err = validate_setup_key(bad).unwrap_err();
        assert!(!err.contains(bad), "the error must not echo the key: {err}");
    }
    validate_setup_key(KEY).unwrap();
}

#[tokio::test]
async fn management_url_validation_enforces_https_origin_and_ssrf_rules() {
    for bad in [
        "http://api.netbird.io:443",
        "https://127.0.0.1:443",
        "https://10.1.2.3",
        "https://172.16.0.1",
        "https://172.16.0.1",
        "https://169.254.169.254",
        "https://100.64.0.1",
        "https://[::1]:443",
        "https://[fe80::1]:443",
        "https://[fc00::1]:443",
        "https://localhost",
        "https://user:pass@example.com",
        "https://example.com/path",
        "https://example.com?x=1",
        "https://example.com#frag",
        "https://exa mple.com",
    ] {
        assert!(
            validate_management_url(bad, false).await.is_err(),
            "must reject {bad}"
        );
    }
    // Use an injected resolver so the test is deterministic offline.
    async fn public_resolver(_host: String, _port: u16) -> Option<Vec<std::net::IpAddr>> {
        Some(vec![std::net::IpAddr::from([93, 184, 216, 34])])
    }
    assert_eq!(
        validate_management_url_with_resolver("https://api.netbird.io:443", false, public_resolver)
            .await
            .unwrap(),
        DEFAULT_MANAGEMENT_URL
    );
    assert_eq!(
        validate_management_url_with_resolver("https://api.netbird.io", false, public_resolver)
            .await
            .unwrap(),
        DEFAULT_MANAGEMENT_URL
    );
    assert_eq!(
        validate_management_url("https://93.184.216.34", false)
            .await
            .unwrap(),
        "https://93.184.216.34:443"
    );
    // Explicit opt-in allows private, loopback, link-local and CGNAT ranges.
    for allowed in [
        "https://10.1.2.3",
        "https://172.16.0.20:8443",
        "https://127.0.0.1:443",
        "https://169.254.1.1",
        "https://100.64.0.1",
    ] {
        assert!(
            validate_management_url(allowed, true).await.is_ok(),
            "opt-in must allow {allowed}"
        );
    }
    assert_eq!(
        validate_management_url("https://10.1.2.3", true)
            .await
            .unwrap(),
        "https://10.1.2.3:443"
    );
    // Hard-blocked ranges stay refused even with the opt-in.
    for blocked in ["https://224.0.0.1", "https://0.0.0.0"] {
        assert!(
            validate_management_url(blocked, true).await.is_err(),
            "opt-in must not allow {blocked}"
        );
    }
}

#[test]
fn document_builders_produce_the_required_shapes() {
    let fresh = apply_document(false, KEY, DEFAULT_MANAGEMENT_URL).unwrap();
    let docs = yaml_docs(&fresh);
    assert_eq!(docs.len(), 1);
    assert_eq!(docs[0]["kind"], "ExtensionServiceConfig");
    assert_eq!(docs[0]["name"], "netbird");
    let env = docs[0]["environment"].as_array().unwrap();
    assert_eq!(env, &vec![json!(format!("NB_SETUP_KEY={KEY}"))]);
    assert!(!fresh.contains("NB_ADMIN_URL"));

    let existing = apply_document(true, KEY, "https://mgmt.example.com:8443").unwrap();
    let docs = yaml_docs(&existing);
    assert_eq!(docs.len(), 2);
    assert_eq!(docs[0]["$patch"], "delete");
    assert_eq!(docs[0]["name"], "netbird");
    let env = docs[1]["environment"].as_array().unwrap();
    assert_eq!(
        env,
        &vec![
            json!(format!("NB_SETUP_KEY={KEY}")),
            json!("NB_MANAGEMENT_URL=https://mgmt.example.com:8443"),
        ]
    );
    assert!(!existing.contains("NB_ADMIN_URL"));

    let replacement = replacement_document(DEFAULT_MANAGEMENT_URL).unwrap();
    let docs = yaml_docs(&replacement);
    assert_eq!(docs.len(), 2);
    assert_eq!(docs[0]["$patch"], "delete");
    assert_eq!(docs[0]["kind"], "ExtensionServiceConfig");
    assert_eq!(docs[0]["name"], "netbird");
    assert_eq!(docs[1]["kind"], "ExtensionServiceConfig");
    assert_eq!(docs[1]["name"], "netbird");
    assert_eq!(
        docs[1]["environment"].as_array().unwrap(),
        &vec![json!("NB_LOG_LEVEL=info")]
    );
    assert!(!replacement.contains("NB_SETUP_KEY"));
    let replacement_custom = replacement_document("https://mgmt.example.com:8443").unwrap();
    let custom_docs = yaml_docs(&replacement_custom);
    assert_eq!(
        custom_docs[1]["environment"].as_array().unwrap(),
        &vec![
            json!("NB_LOG_LEVEL=info"),
            json!("NB_MANAGEMENT_URL=https://mgmt.example.com:8443"),
        ]
    );
    assert!(!replacement_custom.contains("NB_SETUP_KEY"));

    let delete = yaml_docs(&delete_document().unwrap());
    assert_eq!(delete.len(), 1);
    assert_eq!(delete[0]["$patch"], "delete");
    assert_eq!(delete[0]["name"], "netbird");

    assert!(has_netbird_extension(&existing));
    assert!(!has_netbird_extension(MACHINE_CONFIG));
}

#[test]
fn status_mapping_covers_running_stopped_absent_and_wt0() {
    let no_wt0 = vec![json!({
        "spec": { "linkName": "eth0", "address": "10.0.0.5/24" }
    })];
    let absent: Vec<Value> = Vec::new();
    let other_service = vec![json!({
        "metadata": { "id": "ext-zfs" },
        "spec": { "running": true }
    })];

    let running = map_live(&runnable_services(), &wt0_addresses());
    assert_eq!(running.service_state, "running");
    assert_eq!(running.netbird_ip.as_deref(), Some("100.64.7.9"));
    assert!(running.connected);

    let no_ip = map_live(&runnable_services(), &no_wt0);
    assert_eq!(no_ip.service_state, "running");
    assert_eq!(no_ip.netbird_ip, None);
    assert!(!no_ip.connected);

    let stopped = map_live(&stopped_services(), &wt0_addresses());
    assert_eq!(stopped.service_state, "stopped");
    assert!(!stopped.connected);

    let gone = map_live(&absent, &wt0_addresses());
    assert_eq!(gone.service_state, "absent");
    assert!(!gone.connected);

    let other = map_live(&other_service, &no_wt0);
    assert_eq!(other.service_state, "absent");
    assert!(!other.connected);
}

#[test]
fn alert_transitions_only_fire_on_enabled_changes() {
    assert_eq!(alert_transition(None, true, false), (None, Some(false)));
    assert_eq!(
        alert_transition(Some(true), true, false),
        (Some(AlertTransition::Lost), Some(false))
    );
    assert_eq!(
        alert_transition(Some(false), true, false),
        (None, Some(false))
    );
    assert_eq!(
        alert_transition(Some(false), true, true),
        (Some(AlertTransition::Restored), Some(true))
    );
    assert_eq!(alert_transition(Some(true), true, true), (None, Some(true)));
    assert_eq!(alert_transition(Some(false), false, true), (None, None));
    assert_eq!(alert_transition(Some(true), false, false), (None, None));

    let lost = alert_spec(AlertTransition::Lost);
    assert_eq!(lost.event, EVENT_REMOTE_ACCESS_LOST);
    assert_eq!(lost.severity, SEVERITY_ERROR);
    let restored = alert_spec(AlertTransition::Restored);
    assert_eq!(restored.event, EVENT_REMOTE_ACCESS_RESTORED);
    assert_eq!(restored.severity, SEVERITY_WARNING);

    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let manager = Manager::new(node, keys, "");
    assert_eq!(manager.observe(true, false), None);
    assert_eq!(manager.observe(true, false), None);
    assert_eq!(manager.observe(true, true), Some(AlertTransition::Restored));
    assert_eq!(manager.observe(true, false), Some(AlertTransition::Lost));
    assert_eq!(manager.observe(false, true), None);
    assert_eq!(manager.observe(true, false), None);
}

#[tokio::test]
async fn put_applies_guardedly_and_replacement_drops_the_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("remote-access.json").display().to_string();
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with_path(node.clone(), keys.clone(), &path);

    let view = put(&state, put_request(KEY, None, false)).await.unwrap();
    assert!(view.enabled);
    assert_eq!(view.management_url, DEFAULT_MANAGEMENT_URL);
    assert_eq!(view.service_state, "absent");
    assert_eq!(view.netbird_ip, None);
    assert!(!view.connected);
    assert!(view.last_apply.is_some());
    assert!(view.last_poll.is_some());
    assert!(view.setup_key_pending);
    assert!(!view.cleanup_failed);
    let view_json = serde_json::to_string(&view).unwrap();
    assert!(
        !view_json.contains(KEY),
        "status must never contain the key"
    );

    let patches = node.patches();
    assert_eq!(patches.len(), 1, "no certSAN without a managed domain");
    assert_eq!(patches[0].mode, "try");
    assert!(patches[0].patch.contains("NB_SETUP_KEY="));
    assert!(!patches[0].patch.contains("NB_ADMIN_URL"));
    assert_eq!(keys.key().as_deref(), Some(KEY));
    let applied = state.remote_access.pending_record().unwrap().applied_at;
    assert_eq!(view.last_apply, Some(applied));
    assert_eq!(
        state.node_settings.remote_access().last_apply,
        Some(applied)
    );
    let settings_json = serde_json::to_string(&state.node_settings.get()).unwrap();
    assert!(!settings_json.contains(KEY));
    let persisted = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        !persisted.contains(KEY),
        "the state file must not hold the key"
    );
    assert!(state.remote_access.pending());

    // A second PUT while the guarded change is pending is refused.
    let conflict = put(&state, put_request(KEY, None, false))
        .await
        .unwrap_err();
    assert_eq!(conflict.status, 409);

    node.set_live(runnable_services(), wt0_addresses());
    tick(&state).await;
    assert_eq!(
        state.remote_access.pending_record().unwrap().phase,
        Phase::Settling
    );
    make_settle_ready(&state);
    tick(&state).await;
    let patches = node.patches();
    assert_eq!(patches.len(), 2);
    assert_eq!(patches[1].mode, "no-reboot");
    let replacement = yaml_docs(&patches[1].patch);
    assert_eq!(replacement.len(), 2);
    assert_eq!(replacement[0]["$patch"], "delete");
    assert_eq!(replacement[0]["name"], "netbird");
    assert_eq!(
        replacement[1]["environment"].as_array().unwrap(),
        &vec![json!("NB_LOG_LEVEL=info")]
    );
    assert!(!patches[1].patch.contains("NB_SETUP_KEY"));

    assert_eq!(keys.key(), None, "the Secret is purged after enrolment");
    assert!(!state.remote_access.pending());
    let status = super::status(&state).await.unwrap();
    assert!(status.enabled);
    assert_eq!(status.service_state, "running");
    assert_eq!(status.netbird_ip.as_deref(), Some("100.64.7.9"));
    assert!(status.connected);
    assert!(!status.setup_key_pending);
    assert!(!status.cleanup_failed);
    assert_eq!(
        state.node_settings.remote_access().last_apply,
        Some(applied),
        "finalization keeps the post-patch apply timestamp"
    );
    let persisted = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(!persisted.contains(KEY));
}

#[tokio::test]
async fn put_custom_management_url_sets_nb_management_url_only_then() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys.clone());
    let view = put(
        &state,
        put_request(KEY, Some("https://93.184.216.34:8443"), false),
    )
    .await
    .unwrap();
    assert_eq!(view.management_url, "https://93.184.216.34:8443");
    let patch = &node.patches()[0].patch;
    assert!(patch.contains("NB_MANAGEMENT_URL=https://93.184.216.34:8443"));
    assert!(!patch.contains("NB_ADMIN_URL"));

    node.set_live(runnable_services(), wt0_addresses());
    tick(&state).await;
    make_settle_ready(&state);
    tick(&state).await;
    let replacement = &node.patches()[1].patch;
    assert!(replacement.contains("NB_MANAGEMENT_URL=https://93.184.216.34:8443"));
    assert!(replacement.contains("NB_LOG_LEVEL=info"));
    assert!(!replacement.contains("NB_SETUP_KEY"));
    assert_eq!(keys.key(), None);
}

#[tokio::test]
async fn put_reverts_the_snapshot_and_purges_the_key_on_apply_failure() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys.clone());
    add_managed_domain(&state, "example.test");
    node.fail_mode("try");
    let error = put(&state, put_request(KEY, None, false))
        .await
        .unwrap_err();
    assert_eq!(error.status, 502);
    assert!(!error.message.contains(KEY));

    let patches = node.patches();
    assert_eq!(patches[0].mode, "no-reboot");
    assert!(patches[0].patch.contains("nas.example.test"));
    assert_eq!(patches[1].mode, "try");
    let replaced = node.replaced();
    assert_eq!(replaced.len(), 1);
    assert_eq!(replaced[0].0, MACHINE_CONFIG);
    assert_eq!(replaced[0].1, "no-reboot");
    assert_eq!(keys.key(), None);
    assert!(!state.remote_access.pending());
    assert_eq!(
        state.node_settings.remote_access(),
        RemoteAccessSettings::default()
    );
}

#[tokio::test]
async fn guarded_timeout_reverts_and_purges_the_key() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys.clone());
    put(&state, put_request(KEY, None, false)).await.unwrap();
    assert!(keys.pending().await);
    set_deadline_in_past(&state);
    tick(&state).await;
    let replaced = node.replaced();
    assert_eq!(replaced.len(), 1);
    assert_eq!(replaced[0].0, MACHINE_CONFIG);
    assert_eq!(replaced[0].1, "no-reboot");
    assert_eq!(keys.key(), None);
    assert!(!state.remote_access.pending());
    let settings = state.node_settings.remote_access();
    assert!(!settings.enabled);
    assert_eq!(settings.management_url, DEFAULT_MANAGEMENT_URL);
}

#[tokio::test]
async fn cert_san_is_added_only_for_an_uncovered_managed_domain() {
    // Managed domain present, name not covered: pre-patch adds nas.<domain>.
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys.clone());
    add_managed_domain(&state, "example.test");
    put(&state, put_request(KEY, None, false)).await.unwrap();
    let patches = node.patches();
    assert_eq!(patches.len(), 2);
    assert_eq!(patches[0].mode, "no-reboot");
    let cert_patch: Value = serde_json::from_str(&patches[0].patch).unwrap();
    let sans = cert_patch["machine"]["certSANs"].as_array().unwrap();
    assert!(sans.iter().any(|v| v == "nas.example.test"));
    assert!(sans.iter().any(|v| v == "10.0.0.9"));

    // Already present in machine.certSANs: no pre-patch.
    let covered = MACHINE_CONFIG.replace(
        "    - 10.0.0.9\n",
        "    - 10.0.0.9\n    - nas.example.test\n",
    );
    let node = FakeNode::new(&covered);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys);
    add_managed_domain(&state, "example.test");
    put(&state, put_request(KEY, None, false)).await.unwrap();
    assert_eq!(node.patches().len(), 1);
    assert_eq!(node.patches()[0].mode, "try");

    // Already covered by the node hostname: no pre-patch.
    let node = FakeNode::new(MACHINE_CONFIG);
    node.set_hostname("nas.example.test");
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys);
    add_managed_domain(&state, "example.test");
    put(&state, put_request(KEY, None, false)).await.unwrap();
    assert_eq!(node.patches().len(), 1);
    assert_eq!(node.patches()[0].mode, "try");

    // No managed domain: no pre-patch, rescue access is IP-only (D8).
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys);
    put(&state, put_request(KEY, None, false)).await.unwrap();
    assert_eq!(node.patches().len(), 1);
    assert_eq!(node.patches()[0].mode, "try");
}

#[tokio::test]
async fn delete_stops_the_service_purges_the_secret_and_clears_settings() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys.clone());
    put(&state, put_request(KEY, None, false)).await.unwrap();
    node.set_live(runnable_services(), wt0_addresses());
    tick(&state).await;
    assert!(state.node_settings.remote_access().enabled);

    node.set_live(Vec::new(), Vec::new());
    node.set_config(&format!("{MACHINE_CONFIG}---\n{NETBIRD_DOC}"));
    let view = delete(&state).await.unwrap();
    let patches = node.patches();
    let last = patches.last().unwrap();
    assert_eq!(last.mode, "no-reboot");
    let docs = yaml_docs(&last.patch);
    assert_eq!(docs.len(), 1);
    assert_eq!(docs[0]["$patch"], "delete");
    assert_eq!(docs[0]["name"], "netbird");
    assert_eq!(keys.key(), None);
    assert_eq!(
        state.node_settings.remote_access(),
        RemoteAccessSettings::default()
    );
    assert!(!view.enabled);
    assert_eq!(view.service_state, "absent");
    assert!(!state.remote_access.pending());
}

#[tokio::test]
async fn delete_failure_restores_the_previous_document() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys.clone());
    put(&state, put_request(KEY, None, false)).await.unwrap();
    assert!(keys.pending().await);
    let configured = format!("{MACHINE_CONFIG}---\n{NETBIRD_DOC}");
    node.set_config(&configured);
    node.fail_any.store(true, Ordering::SeqCst);
    let error = delete(&state).await.unwrap_err();
    assert_eq!(error.status, 502);
    let replaced = node.replaced();
    assert_eq!(replaced.len(), 1);
    assert_eq!(replaced[0].0, configured);
    assert_eq!(replaced[0].1, "no-reboot");
    assert!(keys.pending().await);
    assert!(state.node_settings.remote_access().enabled);
}

#[tokio::test]
async fn patch_errors_never_echo_the_setup_key() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys.clone());
    node.fail_mode("try");
    node.set_fail_text(&format!("talosctl rejected NB_SETUP_KEY={KEY}"));
    let error = put(&state, put_request(KEY, None, false))
        .await
        .unwrap_err();
    assert_eq!(error.status, 502);
    assert!(!error.message.contains(KEY), "{}", error.message);
    assert!(error.message.contains("<redacted>"), "{}", error.message);
    assert_eq!(keys.key(), None);
    assert!(!state.remote_access.pending());
}

fn stored_record(id: &str, phase: Phase, management_url: &str) -> ChangeRecord {
    let now = Utc::now();
    ChangeRecord {
        id: id.to_string(),
        phase,
        management_url: management_url.to_string(),
        previous_settings: RemoteAccessSettings::default(),
        previous_config: MACHINE_CONFIG.to_string(),
        previous_cert_sans: vec!["10.0.0.9".to_string()],
        previous_managed_cert_san: None,
        applied_at: now,
        deadline: now + chrono::Duration::seconds(VERIFY_WINDOW_SECONDS),
        settle_ready_at: None,
        replace_done: false,
        purge_done: false,
        settings_done: false,
        attempts: 0,
        retry_at: None,
        last_error: None,
    }
}

fn write_stored(path: &str, pending: Option<ChangeRecord>) {
    let stored = Stored {
        pending,
        dns: None,
        cert_san: None,
        raw_sso_desired: None,
        raw_sso_applied: None,
        raw_sso_error: None,
    };
    std::fs::write(path, serde_json::to_vec_pretty(&stored).unwrap()).unwrap();
}

#[test]
fn bounded_poll_interval_clamps_to_two_through_three_hundred_seconds() {
    assert_eq!(bounded_poll_seconds(None), 10);
    assert_eq!(bounded_poll_seconds(Some("abc")), 10);
    assert_eq!(bounded_poll_seconds(Some("0")), 10);
    assert_eq!(bounded_poll_seconds(Some("1")), 2);
    assert_eq!(bounded_poll_seconds(Some("2")), 2);
    assert_eq!(bounded_poll_seconds(Some("45")), 45);
    assert_eq!(bounded_poll_seconds(Some("300")), 300);
    assert_eq!(bounded_poll_seconds(Some("9999")), 300);
}

#[tokio::test]
async fn dns_name_resolving_to_a_private_address_is_rejected() {
    // `localhost` is caught by the name blocklist.
    let err = validate_management_url("https://localhost:443", false)
        .await
        .unwrap_err();
    assert!(err.contains("allowPrivateManagementUrl"), "{err}");
    assert_eq!(
        validate_management_url("https://localhost:443", true)
            .await
            .unwrap(),
        "https://localhost:443"
    );

    // A non-blocklisted name whose resolver result is private exercises the
    // resolver/address check itself.
    let resolver = |_host: String, _port: u16| async move {
        Some(vec![std::net::IpAddr::from([10, 0, 0, 5])])
    };
    let err =
        validate_management_url_with_resolver("https://intranet.example:443", false, resolver)
            .await
            .unwrap_err();
    assert!(err.contains("allowPrivateManagementUrl"), "{err}");
    let resolver = |_host: String, _port: u16| async move {
        Some(vec![std::net::IpAddr::from([10, 0, 0, 5])])
    };
    assert_eq!(
        validate_management_url_with_resolver("https://intranet.example:443", true, resolver)
            .await
            .unwrap(),
        "https://intranet.example:443"
    );
    let public = |_host: String, _port: u16| async move {
        Some(vec![std::net::IpAddr::from([93, 184, 216, 34])])
    };
    assert!(
        validate_management_url_with_resolver("https://mgmt.example:443", false, public)
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn unresolvable_management_host_fails_closed_without_private_opt_in() {
    let unresolved = |_host: String, _port: u16| async move { None };
    let err = validate_management_url_with_resolver("https://mgmt.example:443", false, unresolved)
        .await
        .unwrap_err();
    assert!(err.contains("could not be resolved"), "{err}");
    let unresolved = |_host: String, _port: u16| async move { None };
    assert_eq!(
        validate_management_url_with_resolver("https://mgmt.example:443", true, unresolved)
            .await
            .unwrap(),
        "https://mgmt.example:443"
    );
    let empty = |_host: String, _port: u16| async move { Some(Vec::new()) };
    let err = validate_management_url_with_resolver("https://mgmt.example:443", false, empty)
        .await
        .unwrap_err();
    assert!(err.contains("could not be resolved"), "{err}");
    let empty = |_host: String, _port: u16| async move { Some(Vec::new()) };
    assert_eq!(
        validate_management_url_with_resolver("https://mgmt.example:443", true, empty)
            .await
            .unwrap(),
        "https://mgmt.example:443"
    );
}

#[tokio::test]
async fn ipv6_management_urls_are_rebracketed_in_the_stored_url_and_env() {
    assert_eq!(
        validate_management_url("https://[2001:4860:4860::8888]", false)
            .await
            .unwrap(),
        "https://[2001:4860:4860::8888]:443"
    );
    assert_eq!(
        validate_management_url("https://[fd00::1]", true)
            .await
            .unwrap(),
        "https://[fd00::1]:443"
    );

    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys);
    let view = put(
        &state,
        put_request(KEY, Some("https://[2001:4860:4860::8888]"), false),
    )
    .await
    .unwrap();
    assert_eq!(view.management_url, "https://[2001:4860:4860::8888]:443");
    assert!(node.patches()[0]
        .patch
        .contains("NB_MANAGEMENT_URL=https://[2001:4860:4860::8888]:443"));

    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys);
    let view = put(&state, put_request(KEY, Some("https://[fd00::1]"), true))
        .await
        .unwrap();
    assert_eq!(view.management_url, "https://[fd00::1]:443");
    assert!(node.patches()[0]
        .patch
        .contains("NB_MANAGEMENT_URL=https://[fd00::1]:443"));
}

#[test]
fn strip_setup_key_removes_the_key_and_keeps_a_valid_environment() {
    let no_key = strip_setup_key_from_config(MACHINE_CONFIG).unwrap();
    assert_eq!(no_key, MACHINE_CONFIG);
    let with_others = format!(
        "{MACHINE_CONFIG}---\napiVersion: v1alpha1\nkind: ExtensionServiceConfig\nname: netbird\nenvironment:\n  - NB_SETUP_KEY=OLDKEY-123\n  - NB_LOG_LEVEL=debug\n"
    );
    let stripped = strip_setup_key_from_config(&with_others).unwrap();
    assert!(!stripped.contains("NB_SETUP_KEY"));
    assert!(stripped.contains("NB_LOG_LEVEL=debug"));
    assert!(stripped.contains("10.0.0.9"));
    let escaped_and_legacy = format!(
        "{MACHINE_CONFIG}---\napiVersion: v1alpha1\nkind: ExtensionServiceConfig\nname: netbird\nenvironment:\n  - \"NB_SETUP\\u005fKEY=escaped-value\"\n  - NB_LOG_LEVEL=debug\n  - NB_SETUP_KEY_LEGACY=keep\n"
    );
    let stripped = strip_setup_key_from_config(&escaped_and_legacy).unwrap();
    assert!(!stripped.contains("escaped-value"));
    assert!(stripped.contains("NB_LOG_LEVEL=debug"));
    assert!(stripped.contains("NB_SETUP_KEY_LEGACY=keep"));
    assert!(stripped.contains("10.0.0.9"));
    let legacy_only = format!(
        "{MACHINE_CONFIG}---\napiVersion: v1alpha1\nkind: ExtensionServiceConfig\nname: netbird\nenvironment:\n  - NB_SETUP_KEY_LEGACY=keep\n"
    );
    assert_eq!(
        strip_setup_key_from_config(&legacy_only).unwrap(),
        legacy_only
    );
    let only_key = format!(
        "{MACHINE_CONFIG}---\napiVersion: v1alpha1\nkind: ExtensionServiceConfig\nname: netbird\nenvironment:\n  - NB_SETUP_KEY=OLDKEY-123\n"
    );
    let stripped = strip_setup_key_from_config(&only_key).unwrap();
    assert!(!stripped.contains("NB_SETUP_KEY"));
    assert!(stripped.contains("NB_LOG_LEVEL=info"));
}

#[tokio::test]
async fn pre_existing_setup_key_is_stripped_from_the_snapshot_and_never_restored() {
    let legacy = format!("legacy-{}-value", "setup");
    let config = format!(
        "{MACHINE_CONFIG}---\napiVersion: v1alpha1\nkind: ExtensionServiceConfig\nname: netbird\nenvironment:\n  - NB_SETUP_KEY={legacy}\n  - NB_LOG_LEVEL=debug\n"
    );
    let node = FakeNode::new(&config);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys.clone());
    put(&state, put_request(KEY, None, false)).await.unwrap();
    let record = state.remote_access.pending_record().unwrap();
    assert!(!record.previous_config.contains("NB_SETUP_KEY"));
    assert!(!record.previous_config.contains(&legacy));
    assert!(record.previous_config.contains("NB_LOG_LEVEL=debug"));

    node.fail_mode("no-reboot");
    node.set_live(runnable_services(), wt0_addresses());
    tick(&state).await;
    let replaced = node.replaced();
    assert_eq!(replaced.len(), 1);
    assert!(!replaced[0].0.contains("NB_SETUP_KEY"));
    assert!(!replaced[0].0.contains(&legacy));
    assert!(replaced[0].0.contains("NB_LOG_LEVEL=debug"));
    assert_eq!(keys.key(), None);
    assert!(!state.remote_access.pending());
}

#[tokio::test(flavor = "multi_thread")]
async fn stale_watchdog_tick_does_not_revert_a_live_put() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys.clone());
    node.block_mode("try");
    let put_state = state.clone();
    let put_task =
        tokio::spawn(async move { put(&put_state, put_request(KEY, None, false)).await });
    node.wait_patch_started().await;
    let advance_state = state.clone();
    let advance_task = tokio::spawn(async move { advance_pending(&advance_state).await });
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    assert!(node.replaced().is_empty());
    node.release_patch();
    let view = put_task.await.unwrap().unwrap();
    assert!(view.enabled);
    advance_task.await.unwrap();
    assert!(
        node.replaced().is_empty(),
        "a stale Applying tick must not revert the live PUT"
    );
    assert_eq!(keys.key().as_deref(), Some(KEY));
    let runtime = state.remote_access.runtime.lock().unwrap();
    let pending = runtime.pending.as_ref().expect("pending record");
    assert_eq!(pending.phase, Phase::Verifying);
}

#[tokio::test(flavor = "multi_thread")]
async fn stale_verifying_tick_ignores_delete_and_a_new_put() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys.clone());
    put(&state, put_request(KEY, None, false)).await.unwrap();
    node.set_live(runnable_services(), wt0_addresses());
    let guard = state.remote_access.config_lock.clone().lock_owned().await;
    let before_calls = node.addresses_calls();
    let advance_state = state.clone();
    let advance_task = tokio::spawn(async move { advance_pending(&advance_state).await });
    for _ in 0..500 {
        if node.addresses_calls() > before_calls {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    assert!(node.addresses_calls() > before_calls);
    let old_patch_count = node.patches().len();
    let mut new_record = state.remote_access.pending_record().unwrap();
    new_record.id = "new-record".to_string();
    new_record.management_url = "https://new.example.com:443".to_string();
    state.remote_access.set_pending(Some(new_record));
    keys.set_key("new-key-1234");
    drop(guard);
    advance_task.await.unwrap();
    assert_eq!(
        node.patches().len(),
        old_patch_count,
        "the stale Verifying tick must not apply the old replacement"
    );
    assert_eq!(keys.key().as_deref(), Some("new-key-1234"));
    assert_eq!(
        state.remote_access.pending_record().unwrap().management_url,
        "https://new.example.com:443"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_and_network_mutations_are_serialised_and_mutually_refused() {
    // Holding the shared lock directly proves FR-NET start blocks on it.
    let shared = Arc::new(tokio::sync::Mutex::new(()));
    let net_node = FakeNetworkNode::new();
    let network = crate::network::Manager::new_with_shared_lock(
        "",
        net_node.clone(),
        shared.clone(),
        Arc::new(|| false),
    );
    let mut state = AppState::for_test("test-secret");
    state.node_settings = Arc::new(SettingsStore::new(""));
    state.network = network;
    let state = Arc::new(state);
    let guard = shared.clone().lock_owned().await;
    let start_state = state.clone();
    let start_task = tokio::spawn(async move {
        start_state
            .network
            .start(crate::network::validate::ChangeRequest {
                link: "eth0".into(),
                mtu: Some(1400),
                ..Default::default()
            })
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    assert_eq!(
        net_node.machine_config_calls(),
        0,
        "FR-NET start must contend on the shared node-config lock"
    );
    drop(guard);
    let change = start_task.await.unwrap().unwrap();
    assert_eq!(change.phase.as_str(), "applying");
    assert_eq!(net_node.machine_config_calls(), 1);

    // With a remote change pending, FR-NET start returns 409 by the peer check.
    let shared = Arc::new(tokio::sync::Mutex::new(()));
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let remote = Manager::new_with_lock(node.clone(), keys.clone(), "", shared.clone());
    let remote_check = {
        let remote = remote.clone();
        Arc::new(move || remote.pending())
    };
    let net_node = FakeNetworkNode::new();
    let network = crate::network::Manager::new_with_shared_lock(
        "",
        net_node.clone(),
        shared.clone(),
        remote_check,
    );
    let mut state = AppState::for_test("test-secret");
    state.node_settings = Arc::new(SettingsStore::new(""));
    state.remote_access = remote;
    let state = Arc::new(state);
    put(&state, put_request(KEY, None, false)).await.unwrap();
    let conflict = network
        .start(crate::network::validate::ChangeRequest {
            link: "eth0".into(),
            mtu: Some(1400),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(conflict.status, 409, "{}", conflict.message);
    assert_eq!(net_node.machine_config_calls(), 0);

    // While an FR-NET change is pending, remote PUT and DELETE return 409.
    let shared = Arc::new(tokio::sync::Mutex::new(()));
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let remote = Manager::new_with_lock(node.clone(), keys.clone(), "", shared.clone());
    let remote_check = {
        let remote = remote.clone();
        Arc::new(move || remote.pending())
    };
    let net_node = FakeNetworkNode::new();
    let network =
        crate::network::Manager::new_with_shared_lock("", net_node, shared.clone(), remote_check);
    let mut state = AppState::for_test("test-secret");
    state.node_settings = Arc::new(SettingsStore::new(""));
    state.remote_access = remote;
    state.network = network;
    let state = Arc::new(state);
    let change = state
        .network
        .start(crate::network::validate::ChangeRequest {
            link: "eth0".into(),
            mtu: Some(1400),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(change.phase.as_str(), "applying");
    assert_eq!(
        put(&state, put_request(KEY, None, false))
            .await
            .unwrap_err()
            .status,
        409
    );
    assert_eq!(delete(&state).await.unwrap_err().status, 409);
    assert!(node.patches().is_empty());
}

#[tokio::test]
async fn replacement_failure_reverts_and_purges_the_key() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys.clone());
    put(&state, put_request(KEY, None, false)).await.unwrap();
    node.set_live(runnable_services(), wt0_addresses());
    node.fail_mode("no-reboot");
    tick(&state).await;
    let replaced = node.replaced();
    assert_eq!(replaced.len(), 1);
    assert_eq!(replaced[0].0, MACHINE_CONFIG);
    assert_eq!(replaced[0].1, "no-reboot");
    assert_eq!(keys.key(), None);
    assert!(!state.remote_access.pending());
    assert_eq!(
        state.node_settings.remote_access(),
        RemoteAccessSettings::default()
    );
}

#[tokio::test]
async fn purge_failure_keeps_finalizing_pending_and_retries() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys.clone());
    put(&state, put_request(KEY, None, false)).await.unwrap();
    node.set_live(runnable_services(), wt0_addresses());
    keys.set_fail_purge(true);
    tick(&state).await;
    assert!(keys.pending().await);
    assert_eq!(
        state.remote_access.pending_record().unwrap().phase,
        Phase::Finalizing
    );
    let patches = node.patches().len();
    let attempts = state.remote_access.pending_record().unwrap().attempts;
    tick(&state).await;
    assert_eq!(
        state.remote_access.pending_record().unwrap().attempts,
        attempts,
        "the backoff defers an immediate retry"
    );
    make_retry_due(&state);
    tick(&state).await;
    assert_eq!(node.patches().len(), patches, "replacement is not repeated");
    assert_eq!(
        state.remote_access.pending_record().unwrap().phase,
        Phase::Finalizing
    );
    keys.set_fail_purge(false);
    make_retry_due(&state);
    tick(&state).await;
    assert_eq!(
        state.remote_access.pending_record().unwrap().phase,
        Phase::Settling
    );
    make_settle_ready(&state);
    tick(&state).await;
    assert!(!state.remote_access.pending());
    assert_eq!(keys.key(), None);
    let view = super::status(&state).await.unwrap();
    assert!(view.connected);
}

#[tokio::test]
async fn revert_purge_failure_keeps_reverting_pending_and_retries() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys.clone());
    put(&state, put_request(KEY, None, false)).await.unwrap();
    set_deadline_in_past(&state);
    keys.set_fail_purge(true);
    tick(&state).await;
    assert_eq!(
        state.remote_access.pending_record().unwrap().phase,
        Phase::Reverting
    );
    assert_eq!(node.replaced().len(), 1);
    assert!(keys.pending().await);
    keys.set_fail_purge(false);
    make_retry_due(&state);
    tick(&state).await;
    assert!(!state.remote_access.pending());
    assert_eq!(
        node.replaced().len(),
        1,
        "completed replace stage must not be re-applied while purge retries"
    );
    assert_eq!(keys.key(), None);
    assert!(!state.node_settings.remote_access().enabled);
}

#[tokio::test]
async fn finalize_settings_failure_keeps_pending_and_retries() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys.clone());
    put(&state, put_request(KEY, None, false)).await.unwrap();
    node.set_live(runnable_services(), wt0_addresses());
    state.node_settings.set_fail_writes(true);
    tick(&state).await;
    // Purge happened, but the settings write failed: keep Finalizing so the
    // watchdog retries instead of claiming the apply completed.
    assert_eq!(keys.key(), None);
    assert_eq!(
        state.remote_access.pending_record().unwrap().phase,
        Phase::Finalizing
    );
    state.node_settings.set_fail_writes(false);
    make_retry_due(&state);
    tick(&state).await;
    assert_eq!(
        state.remote_access.pending_record().unwrap().phase,
        Phase::Settling
    );
    make_settle_ready(&state);
    tick(&state).await;
    assert!(!state.remote_access.pending());
    assert!(state.node_settings.remote_access().enabled);
}

#[tokio::test]
async fn delete_purge_failure_restores_a_key_free_snapshot() {
    let legacy = format!("legacy-{}-value", "setup");
    let config = format!(
        "{MACHINE_CONFIG}---\napiVersion: v1alpha1\nkind: ExtensionServiceConfig\nname: netbird\nenvironment:\n  - NB_SETUP_KEY={legacy}\n"
    );
    let node = FakeNode::new(&config);
    let keys = FakeKeys::new();
    keys.set_key(&legacy);
    let state = state_with(node.clone(), keys.clone());
    state
        .node_settings
        .update_remote_access(RemoteAccessSettings {
            enabled: true,
            ..Default::default()
        })
        .unwrap();
    keys.set_fail_purge(true);
    let error = delete(&state).await.unwrap_err();
    assert_eq!(error.status, 502);
    let replaced = node.replaced();
    assert_eq!(replaced.len(), 1);
    assert!(!replaced[0].0.contains("NB_SETUP_KEY"));
    assert!(!replaced[0].0.contains(&legacy));
    assert!(replaced[0].0.contains("NB_LOG_LEVEL=info"));
    assert!(state.node_settings.remote_access().enabled);
}

#[tokio::test]
async fn delete_settings_failure_does_not_clear_pending_or_observe() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys.clone());
    put(&state, put_request(KEY, None, false)).await.unwrap();
    node.set_live(runnable_services(), wt0_addresses());
    tick(&state).await;
    make_settle_ready(&state);
    tick(&state).await;
    // Start a second pending enrolment so the failed DELETE has a live
    // pending record that must survive.
    put(&state, put_request(KEY, None, false)).await.unwrap();
    assert!(state.remote_access.pending());
    let pending_id = state.remote_access.pending_record().unwrap().id;
    let configured = format!("{MACHINE_CONFIG}---\n{NETBIRD_DOC}");
    node.set_config(&configured);
    node.set_live(Vec::new(), Vec::new());
    state.node_settings.set_fail_writes(true);
    let error = delete(&state).await.unwrap_err();
    assert_eq!(error.status, 500);
    assert_eq!(node.replaced()[0].0, configured);
    assert!(state.node_settings.remote_access().enabled);
    assert_eq!(
        state.remote_access.runtime.lock().unwrap().last_connected,
        Some(true),
        "a failed DELETE must not observe a disabled transition"
    );
    let surviving = state
        .remote_access
        .pending_record()
        .expect("the in-flight pending record must survive a failed DELETE");
    assert_eq!(surviving.id, pending_id);
    assert_eq!(surviving.phase, Phase::Verifying);
    assert!(state.remote_access.pending());
    state.node_settings.set_fail_writes(false);
    let view = delete(&state).await.unwrap();
    assert!(!view.enabled);
    assert!(state.remote_access.pending_record().is_none());
}

#[tokio::test]
async fn post_enrolment_restart_does_not_emit_false_alerts() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys.clone());
    put(&state, put_request(KEY, None, false)).await.unwrap();
    node.set_live(runnable_services(), wt0_addresses());
    node.drop_live_on_patch("NB_LOG_LEVEL=info");
    tick(&state).await;
    // The replacement patch restarted the service; the settle window keeps
    // pending set and suppresses any alert observation.
    assert_eq!(
        state.remote_access.pending_record().unwrap().phase,
        Phase::Settling
    );
    assert_eq!(
        state.remote_access.runtime.lock().unwrap().last_connected,
        None
    );
    tick(&state).await;
    assert_eq!(
        state.remote_access.pending_record().unwrap().phase,
        Phase::Settling
    );
    assert_eq!(
        state.remote_access.runtime.lock().unwrap().last_connected,
        None
    );
    // Once connected is observed after the replacement, settle completes and
    // seeds the baseline connected; a later drop is a real Lost transition.
    node.set_live(runnable_services(), wt0_addresses());
    make_settle_ready(&state);
    tick(&state).await;
    assert!(!state.remote_access.pending());
    assert_eq!(
        state.remote_access.runtime.lock().unwrap().last_connected,
        Some(true)
    );
    node.set_live(stopped_services(), Vec::new());
    tick(&state).await;
    assert_eq!(
        state.remote_access.runtime.lock().unwrap().last_connected,
        Some(false)
    );
}

#[tokio::test]
async fn api_restart_recovers_a_persisted_applying_record() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("remote-access.json").display().to_string();
    write_stored(
        &path,
        Some(stored_record(
            "apply-1",
            Phase::Applying,
            DEFAULT_MANAGEMENT_URL,
        )),
    );
    let node = FakeNode::new("modified-current-config");
    let keys = FakeKeys::new();
    keys.set_key(KEY);
    let state = state_with_path(node.clone(), keys.clone(), &path);
    assert!(state.remote_access.pending());
    tick(&state).await;
    assert_eq!(node.replaced().len(), 1);
    assert_eq!(node.replaced()[0].0, MACHINE_CONFIG);
    assert_eq!(keys.key(), None);
    assert!(!state.remote_access.pending());
    assert_eq!(
        state.node_settings.remote_access(),
        RemoteAccessSettings::default()
    );
}

#[tokio::test]
async fn api_restart_recovers_a_persisted_verifying_record() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("remote-access.json").display().to_string();
    let applied_at = Utc::now() - chrono::Duration::seconds(60);
    let mut record = stored_record(
        "verify-1",
        Phase::Verifying,
        "https://mgmt.example.com:8443",
    );
    record.applied_at = applied_at;
    write_stored(&path, Some(record));
    let node = FakeNode::new(MACHINE_CONFIG);
    node.set_live(runnable_services(), wt0_addresses());
    let keys = FakeKeys::new();
    keys.set_key(KEY);
    let state = state_with_path(node.clone(), keys.clone(), &path);
    tick(&state).await;
    make_settle_ready(&state);
    tick(&state).await;
    let patches = node.patches();
    assert_eq!(patches.len(), 1);
    assert_eq!(patches[0].mode, "no-reboot");
    assert!(patches[0].patch.contains("NB_LOG_LEVEL=info"));
    assert!(patches[0]
        .patch
        .contains("NB_MANAGEMENT_URL=https://mgmt.example.com:8443"));
    assert_eq!(keys.key(), None);
    assert!(!state.remote_access.pending());
    let settings = state.node_settings.remote_access();
    assert!(settings.enabled);
    assert_eq!(settings.management_url, "https://mgmt.example.com:8443");
    assert_eq!(
        settings.last_apply,
        Some(applied_at),
        "restart recovery must preserve the post-patch apply timestamp"
    );
}

#[test]
fn cleanup_backoff_is_exponential_and_capped() {
    assert_eq!(cleanup_backoff_seconds(1), 2);
    assert_eq!(cleanup_backoff_seconds(2), 4);
    assert_eq!(cleanup_backoff_seconds(3), 8);
    assert_eq!(cleanup_backoff_seconds(4), 16);
    assert_eq!(cleanup_backoff_seconds(6), 64);
    assert_eq!(cleanup_backoff_seconds(7), 120);
    assert_eq!(cleanup_backoff_seconds(8), 120);
    assert_eq!(cleanup_backoff_seconds(100), 120);
    let spec = cleanup_failed_alert_spec("purge failed", 8);
    assert_eq!(spec.event, EVENT_REMOTE_ACCESS_CLEANUP_FAILED);
    assert_eq!(spec.severity, SEVERITY_ERROR);
    assert!(spec.message.contains("8 attempts"));
}

#[tokio::test]
async fn revert_settings_failure_skips_completed_replace_and_purge_stages() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys.clone());
    put(&state, put_request(KEY, None, false)).await.unwrap();
    set_deadline_in_past(&state);
    state.node_settings.set_fail_writes(true);
    tick(&state).await;
    let record = state.remote_access.pending_record().unwrap();
    assert_eq!(record.phase, Phase::Reverting);
    assert!(
        record.replace_done,
        "replace succeeded on the first attempt"
    );
    assert!(record.purge_done, "purge succeeded on the first attempt");
    assert!(!record.settings_done, "settings write failed");
    assert_eq!(node.replaced().len(), 1);
    assert_eq!(keys.key(), None);
    assert_eq!(keys.purges(), 1);
    state.node_settings.set_fail_writes(false);
    make_retry_due(&state);
    tick(&state).await;
    assert!(!state.remote_access.pending());
    assert_eq!(
        node.replaced().len(),
        1,
        "completed replace stage must not be re-applied while settings retry"
    );
    assert_eq!(
        keys.purges(),
        1,
        "completed purge stage must not be re-applied while settings retry"
    );
    assert_eq!(keys.key(), None);
    assert!(!state.node_settings.remote_access().enabled);
}

#[tokio::test(flavor = "multi_thread")]
async fn persistent_purge_failure_reaches_failed_unblocks_network_and_delete_clears() {
    let shared = Arc::new(tokio::sync::Mutex::new(()));
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let remote = Manager::new_with_lock(node.clone(), keys.clone(), "", shared.clone());
    let remote_check = {
        let remote = remote.clone();
        Arc::new(move || remote.pending())
    };
    let net_node = FakeNetworkNode::new();
    let probe_network = crate::network::Manager::new_with_shared_lock(
        "",
        net_node.clone(),
        shared.clone(),
        remote_check,
    );
    let mut state = AppState::for_test("test-secret");
    state.node_settings = Arc::new(SettingsStore::new(""));
    state.remote_access = remote;
    let state = Arc::new(state);

    put(&state, put_request(KEY, None, false)).await.unwrap();
    node.set_live(runnable_services(), wt0_addresses());
    keys.set_fail_purge(true);
    tick(&state).await;
    for _ in 1..CLEANUP_MAX_ATTEMPTS {
        make_retry_due(&state);
        tick(&state).await;
    }
    let record = state.remote_access.pending_record().unwrap();
    assert_eq!(record.phase, Phase::Failed);
    assert_eq!(record.attempts, CLEANUP_MAX_ATTEMPTS);
    assert!(
        !state.remote_access.pending(),
        "a terminal Failed record must stop blocking FR-NET"
    );
    assert!(
        super::status(&state).await.unwrap().cleanup_failed,
        "the status document must expose the terminal failed cleanup state"
    );
    assert!(keys.pending().await);
    let change = probe_network
        .start(crate::network::validate::ChangeRequest {
            link: "eth0".into(),
            mtu: Some(1400),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(change.phase.as_str(), "applying");

    let put_error = put(&state, put_request(KEY, None, false))
        .await
        .unwrap_err();
    assert_eq!(put_error.status, 409);
    assert!(
        put_error.message.contains("DELETE"),
        "{}",
        put_error.message
    );

    keys.set_fail_purge(false);
    let view = delete(&state).await.unwrap();
    assert!(!view.enabled);
    assert!(!view.cleanup_failed);
    assert!(state.remote_access.pending_record().is_none());
    assert_eq!(keys.key(), None);
    node.set_live(Vec::new(), Vec::new());
    let view = put(&state, put_request(KEY, None, false)).await.unwrap();
    assert!(view.enabled);
}

#[test]
fn complete_settle_derives_baseline_from_observation_and_emits_restored() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let manager = Manager::new(node, keys, "");
    manager.runtime.lock().unwrap().last_connected = Some(false);
    assert_eq!(
        manager.complete_settle(Some(true)),
        Some(AlertTransition::Restored),
        "re-enrolment after a recorded loss must emit Restored"
    );
    assert_eq!(manager.runtime.lock().unwrap().last_connected, Some(true));
    assert_eq!(
        manager.complete_settle(Some(false)),
        Some(AlertTransition::Lost)
    );
    manager.runtime.lock().unwrap().last_connected = Some(false);
    assert_eq!(
        manager.complete_settle(Some(false)),
        None,
        "a still-down settle must not duplicate Lost"
    );
    assert_eq!(manager.runtime.lock().unwrap().last_connected, Some(false));
    manager.runtime.lock().unwrap().last_connected = None;
    assert_eq!(manager.complete_settle(Some(false)), None);
    assert_eq!(manager.runtime.lock().unwrap().last_connected, Some(false));
    manager.runtime.lock().unwrap().last_connected = Some(true);
    assert_eq!(
        manager.complete_settle(None),
        None,
        "a failed live read must preserve the baseline and emit no transition"
    );
    assert_eq!(manager.runtime.lock().unwrap().last_connected, Some(true));
}

#[tokio::test]
async fn reenrolment_after_a_recorded_loss_restores_the_true_baseline() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys.clone());
    put(&state, put_request(KEY, None, false)).await.unwrap();
    node.set_live(runnable_services(), wt0_addresses());
    tick(&state).await;
    make_settle_ready(&state);
    tick(&state).await;
    assert_eq!(
        state.remote_access.runtime.lock().unwrap().last_connected,
        Some(true)
    );
    node.set_live(stopped_services(), Vec::new());
    tick(&state).await;
    assert_eq!(
        state.remote_access.runtime.lock().unwrap().last_connected,
        Some(false)
    );
    put(&state, put_request(KEY, None, false)).await.unwrap();
    node.set_live(runnable_services(), wt0_addresses());
    tick(&state).await;
    assert_eq!(
        state.remote_access.runtime.lock().unwrap().last_connected,
        Some(false),
        "baseline stays down while the replacement settles"
    );
    make_settle_ready(&state);
    tick(&state).await;
    assert!(!state.remote_access.pending());
    assert_eq!(
        state.remote_access.runtime.lock().unwrap().last_connected,
        Some(true)
    );
}

#[tokio::test]
async fn settle_completion_discards_a_stale_status_sample() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys.clone());
    put(&state, put_request(KEY, None, false)).await.unwrap();
    node.set_live(runnable_services(), wt0_addresses());
    tick(&state).await;
    assert_eq!(
        state.remote_access.pending_record().unwrap().phase,
        Phase::Settling
    );
    let stale_token = state.remote_access.observation_token();
    assert_eq!(state.remote_access.complete_settle(Some(true)), None);
    assert_eq!(
        state.remote_access.runtime.lock().unwrap().last_connected,
        Some(true)
    );
    assert_eq!(
        state
            .remote_access
            .observe_if_current(stale_token, true, false),
        None,
        "a status read that started before settle completion must be discarded"
    );
    assert_eq!(
        state.remote_access.runtime.lock().unwrap().last_connected,
        Some(true)
    );
    let fresh_token = state.remote_access.observation_token();
    assert_eq!(
        state
            .remote_access
            .observe_if_current(fresh_token, true, false),
        Some(AlertTransition::Lost)
    );
}

#[tokio::test]
async fn sanitize_failure_on_load_quarantines_snapshot_and_still_purges() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("remote-access.json").display().to_string();
    let mut record = stored_record("bad-snapshot", Phase::Applying, DEFAULT_MANAGEMENT_URL);
    record.previous_config = "not: [valid yaml NB_SETUP_KEY=leaked-value".to_string();
    write_stored(&path, Some(record));
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    keys.set_key(KEY);
    let state = state_with_path(node.clone(), keys.clone(), &path);
    let persisted = std::fs::read_to_string(&path).unwrap();
    assert!(!persisted.contains("leaked-value"));
    assert!(!persisted.contains("NB_SETUP_KEY"));
    let record = state.remote_access.pending_record().unwrap();
    assert_eq!(record.phase, Phase::Reverting);
    assert!(record.replace_done);
    assert!(record.previous_config.is_empty());
    tick(&state).await;
    assert!(
        node.replaced().is_empty(),
        "a refused snapshot must never be applied"
    );
    assert_eq!(keys.key(), None);
    assert!(!state.remote_access.pending());
    assert_eq!(
        state.node_settings.remote_access(),
        RemoteAccessSettings::default()
    );
}

#[tokio::test]
async fn delete_rollback_failure_surfaces_both_errors_and_preserves_retry() {
    let configured = format!("{MACHINE_CONFIG}---\n{NETBIRD_DOC}");
    let node = FakeNode::new(&configured);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys.clone());
    state
        .node_settings
        .update_remote_access(RemoteAccessSettings {
            enabled: true,
            ..Default::default()
        })
        .unwrap();
    node.fail_any.store(true, Ordering::SeqCst);
    node.set_fail_replace(true);
    let error = delete(&state).await.unwrap_err();
    assert_eq!(error.status, 502);
    assert!(error.message.contains("removing the NetBird configuration"));
    assert!(error
        .message
        .contains("restoring the previous configuration failed"));
    let record = state
        .remote_access
        .pending_record()
        .expect("a retryable recovery record is preserved");
    assert_eq!(record.phase, Phase::Reverting);
    assert_eq!(record.previous_config, configured);
    assert!(state.node_settings.remote_access().enabled);

    node.fail_any.store(false, Ordering::SeqCst);
    node.set_fail_replace(false);
    tick(&state).await;
    assert!(state.remote_access.pending_record().is_none());
    assert_eq!(node.replaced().len(), 1);
    assert_eq!(node.replaced()[0].0, configured);
}

#[tokio::test]
async fn delete_force_clears_a_failed_record_even_when_rollback_fails() {
    let configured = format!("{MACHINE_CONFIG}---\n{NETBIRD_DOC}");
    let node = FakeNode::new(&configured);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys.clone());
    let mut record = stored_record("failed-1", Phase::Failed, DEFAULT_MANAGEMENT_URL);
    record.previous_config = configured.clone();
    state.remote_access.set_pending(Some(record));
    node.fail_any.store(true, Ordering::SeqCst);
    node.set_fail_replace(true);
    let error = delete(&state).await.unwrap_err();
    assert_eq!(error.status, 502);
    assert!(error
        .message
        .contains("restoring the previous configuration failed"));
    assert!(
        state.remote_access.pending_record().is_none(),
        "DELETE must force-clear a Failed record for an operator escape"
    );
}

#[tokio::test]
async fn delete_rollback_failure_preserves_existing_record_target_flags_and_attempts() {
    let configured = format!("{MACHINE_CONFIG}---\n{NETBIRD_DOC}");
    let node = FakeNode::new(&configured);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys.clone());
    let target = "previous-target: keep-me\n";
    let previous_settings = RemoteAccessSettings {
        enabled: true,
        management_url: "https://target.example:443".to_string(),
        last_apply: Some(Utc::now() - chrono::Duration::minutes(5)),
    };
    let mut record = stored_record("existing-1", Phase::Reverting, "https://target.example:443");
    record.previous_config = target.to_string();
    record.previous_settings = previous_settings.clone();
    record.replace_done = true;
    record.purge_done = false;
    record.settings_done = false;
    record.attempts = 3;
    record.retry_at = Some(Utc::now() + chrono::Duration::seconds(30));
    state.remote_access.set_pending(Some(record));

    node.fail_any.store(true, Ordering::SeqCst);
    node.set_fail_replace(true);
    let error = delete(&state).await.unwrap_err();
    assert_eq!(error.status, 502);
    assert!(error.message.contains("removing the NetBird configuration"));
    assert!(error
        .message
        .contains("restoring the previous configuration failed"));

    let kept = state
        .remote_access
        .pending_record()
        .expect("the existing record must be preserved");
    assert_eq!(kept.id, "existing-1");
    assert_eq!(kept.phase, Phase::Reverting);
    assert_eq!(kept.previous_config, target);
    assert_eq!(kept.previous_settings, previous_settings);
    assert!(kept.replace_done);
    assert!(!kept.purge_done);
    assert!(!kept.settings_done);
    assert_eq!(
        kept.attempts, 4,
        "rollback failure counts without resetting"
    );
    assert!(kept.retry_at.is_some());
}

#[tokio::test]
async fn delete_rollback_success_keeps_retryable_finalizing_and_reverting_records() {
    for phase in [Phase::Finalizing, Phase::Reverting] {
        let configured = format!("{MACHINE_CONFIG}---\n{NETBIRD_DOC}");
        let node = FakeNode::new(&configured);
        let keys = FakeKeys::new();
        let state = state_with(node.clone(), keys.clone());
        let mut record = stored_record("retryable-1", phase, DEFAULT_MANAGEMENT_URL);
        record.previous_config = "previous-target: keep-me\n".to_string();
        record.replace_done = true;
        record.purge_done = false;
        record.settings_done = false;
        record.attempts = 2;
        state.remote_access.set_pending(Some(record));
        node.fail_any.store(true, Ordering::SeqCst);
        let error = delete(&state).await.unwrap_err();
        assert_eq!(error.status, 502);
        assert_eq!(node.replaced().len(), 1);
        assert_eq!(node.replaced()[0].0, configured);
        let kept = state
            .remote_access
            .pending_record()
            .expect("retryable cleanup must stay for the watchdog");
        assert_eq!(kept.id, "retryable-1");
        assert_eq!(kept.phase, phase);
        assert_eq!(kept.previous_config, "previous-target: keep-me\n");
        assert!(kept.replace_done);
        assert!(!kept.purge_done);
        assert!(!kept.settings_done);
        assert_eq!(kept.attempts, 2, "DELETE does not reset attempts");
    }
}

#[tokio::test]
async fn settle_deadline_failed_live_read_keeps_baseline_and_emits_no_alert() {
    for fail_services in [true, false] {
        let node = FakeNode::new(MACHINE_CONFIG);
        let keys = FakeKeys::new();
        let state = state_with(node.clone(), keys.clone());
        put(&state, put_request(KEY, None, false)).await.unwrap();
        node.set_live(runnable_services(), wt0_addresses());
        tick(&state).await;
        assert_eq!(
            state.remote_access.pending_record().unwrap().phase,
            Phase::Settling
        );
        state.remote_access.runtime.lock().unwrap().last_connected = Some(true);
        make_settle_ready(&state);
        make_settle_expired(&state);
        if fail_services {
            node.set_fail_services(true);
        } else {
            node.set_fail_addresses(true);
        }
        tick(&state).await;
        assert!(
            state.remote_access.pending_record().is_none(),
            "deadline still clears the settled record"
        );
        assert_eq!(
            state.remote_access.runtime.lock().unwrap().last_connected,
            Some(true),
            "a failed live read must preserve the baseline, not emit Lost"
        );
    }
}

#[tokio::test]
async fn load_quarantine_resets_finalizing_flags_and_high_attempts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("remote-access.json").display().to_string();
    let previous = RemoteAccessSettings {
        enabled: true,
        management_url: "https://restore.example:443".to_string(),
        last_apply: Some(Utc::now() - chrono::Duration::seconds(30)),
    };
    let mut record = stored_record("bad-finalizing", Phase::Finalizing, DEFAULT_MANAGEMENT_URL);
    record.previous_settings = previous.clone();
    record.previous_config = "not: [valid yaml NB_SETUP_KEY=leaked-value".to_string();
    record.replace_done = true;
    record.purge_done = true;
    record.settings_done = true;
    record.attempts = 7;
    record.retry_at = Some(Utc::now() + chrono::Duration::hours(1));
    write_stored(&path, Some(record));
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    keys.set_key(KEY);
    let state = state_with_path(node.clone(), keys.clone(), &path);
    let quarantined = state.remote_access.pending_record().unwrap();
    assert_eq!(quarantined.phase, Phase::Reverting);
    assert!(quarantined.replace_done);
    assert!(!quarantined.purge_done);
    assert!(!quarantined.settings_done);
    assert_eq!(quarantined.attempts, 0);
    assert!(quarantined.retry_at.is_none());
    assert!(quarantined.previous_config.is_empty());
    tick(&state).await;
    assert!(node.replaced().is_empty());
    assert_eq!(keys.key(), None, "purge runs immediately despite old flag");
    assert_eq!(state.node_settings.remote_access(), previous);
    assert!(state.remote_access.pending_record().is_none());
}

#[test]
fn strip_setup_key_rewrites_only_the_netbird_document() {
    let nb_lf = "apiVersion: v1alpha1\nkind: ExtensionServiceConfig\nname: netbird\nenvironment:\n  - NB_SETUP_KEY=fixture-value\n  - NB_LOG_LEVEL=debug\n";
    let nb_no_nl = nb_lf.trim_end_matches('\n');
    let nb_crlf = nb_lf.replace('\n', "\r\n");
    let nb_escaped = "apiVersion: v1alpha1\nkind: ExtensionServiceConfig\nname: netbird\nenvironment:\n  - \"NB_SETUP\\u005fKEY=escaped-value\"\n  - NB_LOG_LEVEL=debug\n";
    let other_ext = "apiVersion: v1alpha1\nkind: ExtensionServiceConfig\nname: other\nenvironment:\n  - NB_LOG_LEVEL=warn\n  - NB_SETUP_KEY_LEGACY=keep\n# trailing comment\n";
    let no_netbird = "---\nkind: KeepMe\nblob: |\n  ---\n--- # marker\napiVersion: v1alpha1\nkind: ExtensionServiceConfig\nname: other\nenvironment:\n  - NB_LOG_LEVEL=warn\n...\n";

    let cases: Vec<(&str, String, Option<String>, Vec<&str>)> = vec![
        (
            "comment and trailing-space markers, netbird in the middle",
            "kind: Before\nvalue: 'single'\n--- # comment\n{NB}--- \nkind: After\n".to_string(),
            Some(nb_lf.to_string()),
            vec!["NB_LOG_LEVEL=debug"],
        ),
        (
            "indented marker inside a block scalar, netbird last",
            "kind: Before\nblob: |\n  line1\n  ---\n  line2\n---\n{NB}".to_string(),
            Some(nb_lf.to_string()),
            vec!["NB_LOG_LEVEL=debug"],
        ),
        (
            "leading marker and document end markers, netbird first",
            "---\n{NB}...\n---\nkind: Tail\n...\n".to_string(),
            Some(nb_lf.to_string()),
            vec!["NB_LOG_LEVEL=debug"],
        ),
        (
            "CRLF document and markers, netbird in the middle",
            "apiVersion: v1alpha1\r\nkind: Before\r\n--- # crlf\r\n{NB}--- \r\nkind: Tail\r\n"
                .to_string(),
            Some(nb_crlf),
            vec!["NB_LOG_LEVEL=debug"],
        ),
        (
            "no final newline, netbird last",
            "kind: Before\n---\n{NB}".to_string(),
            Some(nb_no_nl.to_string()),
            vec!["NB_LOG_LEVEL=debug"],
        ),
        (
            "second non-netbird ExtensionServiceConfig keeps its bytes",
            format!("---\n{{NB}}---\n{other_ext}...\n"),
            Some(nb_lf.to_string()),
            vec!["NB_LOG_LEVEL=debug"],
        ),
        (
            "escaped key name is removed with a rewrite",
            "kind: Before\n---\n{NB}---\nkind: After\n".to_string(),
            Some(nb_escaped.to_string()),
            vec!["NB_LOG_LEVEL=debug"],
        ),
        (
            "no netbird document is byte-identical",
            no_netbird.to_string(),
            None,
            vec![],
        ),
    ];

    for (name, template, nb_body, expected_env) in cases {
        let raw = match &nb_body {
            Some(body) => template.replace("{NB}", body),
            None => template.clone(),
        };
        let stripped = strip_setup_key_from_config(&raw).unwrap_or_else(|e| panic!("{name}: {e}"));
        let Some(body) = nb_body else {
            assert_eq!(stripped, raw, "{name}: must be byte-identical");
            continue;
        };
        let parts: Vec<&str> = template.split("{NB}").collect();
        assert_eq!(parts.len(), 2, "{name}");
        let prefix = parts[0];
        let suffix = parts[1];
        assert!(
            stripped.starts_with(prefix),
            "{name}: untouched prefix bytes changed\n{stripped:?}"
        );
        assert!(
            stripped.ends_with(suffix),
            "{name}: untouched suffix bytes changed\n{stripped:?}"
        );
        assert!(stripped.len() >= prefix.len() + suffix.len(), "{name}");
        let rewritten = &stripped[prefix.len()..stripped.len() - suffix.len()];
        assert!(
            !rewritten.contains("NB_SETUP_KEY="),
            "{name}: key remains\n{rewritten}"
        );
        assert!(
            !rewritten.contains("escaped-value"),
            "{name}: escaped key remains\n{rewritten}"
        );
        if !body.ends_with('\n') {
            assert!(
                !rewritten.ends_with('\n'),
                "{name}: final-newline style changed"
            );
        }
        let value: serde_yaml::Value =
            serde_yaml::from_str(rewritten).unwrap_or_else(|e| panic!("{name}: {e}\n{rewritten}"));
        let env: Vec<String> = value
            .get("environment")
            .and_then(|v| v.as_sequence())
            .map(|seq| {
                seq.iter()
                    .filter_map(|item| item.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(
            env,
            expected_env
                .iter()
                .map(|entry| entry.to_string())
                .collect::<Vec<_>>(),
            "{name}: {rewritten}"
        );
    }
}

#[derive(Default, Clone)]
struct FakeDnsRecord {
    id: String,
    fqdn: String,
    target: String,
    owned: bool,
    record_type: String,
}

impl FakeDnsRecord {
    fn is_a(&self) -> bool {
        self.record_type.is_empty() || self.record_type.eq_ignore_ascii_case("A")
    }
}

#[derive(Default)]
struct FakeManagementDnsInner {
    records: Vec<FakeDnsRecord>,
    next_id: u32,
    creates: u32,
    updates: u32,
    deletes: u32,
    reconciles: u32,
    requested: Vec<String>,
    events: Vec<String>,
}

#[derive(Default)]
struct FakeManagementDns {
    inner: StdMutex<FakeManagementDnsInner>,
    provider: StdMutex<String>,
    fail_reconcile: AtomicBool,
    fail_delete: AtomicBool,
    fail_refresh: AtomicBool,
    delay_ms: StdMutex<Option<u64>>,
    active: AtomicUsize,
    max_active: AtomicUsize,
    entered: tokio::sync::Notify,
    delete_observer: StdMutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl FakeManagementDns {
    fn with_existing(fqdn: &str, target: &str, owned: bool) -> Arc<Self> {
        let fake = Arc::new(Self::default());
        *fake.provider.lock().unwrap() = "ovh".into();
        fake.inner.lock().unwrap().records.push(FakeDnsRecord {
            id: "99".into(),
            fqdn: fqdn.into(),
            target: target.into(),
            owned,
            record_type: "A".into(),
        });
        fake
    }
    fn set_provider(&self, provider: &str) {
        *self.provider.lock().unwrap() = provider.to_string();
    }
    fn set_delay(&self, ms: u64) {
        *self.delay_ms.lock().unwrap() = Some(ms);
    }
    fn set_delete_observer(&self, observer: Arc<dyn Fn() + Send + Sync>) {
        *self.delete_observer.lock().unwrap() = Some(observer);
    }
    fn max_concurrent(&self) -> usize {
        self.max_active.load(Ordering::SeqCst)
    }
    fn counts(&self) -> (u32, u32, u32, u32) {
        let inner = self.inner.lock().unwrap();
        (
            inner.creates,
            inner.updates,
            inner.deletes,
            inner.reconciles,
        )
    }
    fn target(&self) -> Option<String> {
        self.inner
            .lock()
            .unwrap()
            .records
            .first()
            .map(|record| record.target.clone())
    }
    fn target_for(&self, fqdn: &str) -> Option<String> {
        self.inner
            .lock()
            .unwrap()
            .records
            .iter()
            .find(|record| record.fqdn == fqdn)
            .map(|record| record.target.clone())
    }
    fn requested_fqdns(&self) -> Vec<String> {
        self.inner.lock().unwrap().requested.clone()
    }
    fn events(&self) -> Vec<String> {
        self.inner.lock().unwrap().events.clone()
    }
    fn external_delete(&self, fqdn: &str) {
        self.inner
            .lock()
            .unwrap()
            .records
            .retain(|record| record.fqdn != fqdn);
    }
    fn external_edit_target(&self, fqdn: &str, target: &str) {
        if let Some(record) = self
            .inner
            .lock()
            .unwrap()
            .records
            .iter_mut()
            .find(|record| record.fqdn == fqdn)
        {
            record.target = target.to_string();
        }
    }
    fn external_conflict(&self, fqdn: &str) {
        self.inner.lock().unwrap().records.push(FakeDnsRecord {
            id: "conflict".into(),
            fqdn: fqdn.into(),
            target: "other.example.test".into(),
            owned: false,
            record_type: "CNAME".into(),
        });
    }
    fn has_non_a(&self, fqdn: &str) -> bool {
        self.inner
            .lock()
            .unwrap()
            .records
            .iter()
            .any(|record| record.fqdn == fqdn && !record.is_a())
    }

    fn reconcile_inner(
        &self,
        base_domain: &str,
        fqdn: &str,
        ip: &str,
        previous: Option<&DnsState>,
    ) -> DnsState {
        let provider = {
            let provider = self.provider.lock().unwrap().clone();
            if provider.is_empty() {
                "ovh".to_string()
            } else {
                provider
            }
        };
        let error_state = |message: String| {
            let mut state = match previous {
                Some(previous) => previous.clone(),
                None => DnsState {
                    fqdn: fqdn.to_string(),
                    target: ip.to_string(),
                    provider: provider.clone(),
                    base_domain: base_domain.to_string(),
                    ..Default::default()
                },
            };
            state.status = "error".into();
            state.error = message;
            state.updated_at = Some(Utc::now());
            state
        };
        if self.fail_reconcile.load(Ordering::SeqCst) {
            return error_state("provider rejected the A record".into());
        }
        let mut inner = self.inner.lock().unwrap();
        inner.reconciles += 1;
        inner.requested.push(fqdn.to_string());
        let make = |id: String, owned: bool| DnsState {
            fqdn: fqdn.to_string(),
            target: ip.to_string(),
            provider: provider.clone(),
            zone: base_domain.to_string(),
            record_id: id,
            owned,
            status: "ok".into(),
            error: String::new(),
            updated_at: Some(Utc::now()),
            base_domain: base_domain.to_string(),
            credentials_secret: "fake-creds".to_string(),
            provider_config: Default::default(),
            refresh_pending: false,
            pending_cleanup: None,
        };
        let conflicting = inner
            .records
            .iter()
            .any(|record| record.fqdn == fqdn && !record.is_a());
        if conflicting {
            return error_state(format!("another DNS record already exists at {fqdn}"));
        }
        let existing = inner
            .records
            .iter()
            .find(|record| record.fqdn == fqdn)
            .cloned();
        let mut changed = false;
        let mut state = match existing {
            Some(mut record) => {
                if record.target == ip {
                    make(record.id.clone(), record.owned)
                } else {
                    let ours = record.owned
                        || previous.is_some_and(|p| p.owned && p.record_id == record.id);
                    if ours {
                        record.target = ip.to_string();
                        record.owned = true;
                        let id = record.id.clone();
                        if let Some(slot) = inner
                            .records
                            .iter_mut()
                            .find(|candidate| candidate.fqdn == fqdn)
                        {
                            *slot = record;
                        }
                        inner.updates += 1;
                        changed = true;
                        make(id, true)
                    } else {
                        return error_state(format!(
                            "a different A record already exists at {fqdn}"
                        ));
                    }
                }
            }
            None => {
                inner.next_id += 1;
                let id = inner.next_id.max(1).to_string();
                inner.records.push(FakeDnsRecord {
                    id: id.clone(),
                    fqdn: fqdn.to_string(),
                    target: ip.to_string(),
                    owned: true,
                    record_type: "A".into(),
                });
                inner.creates += 1;
                inner.events.push(format!("create:{fqdn}"));
                changed = true;
                make(id, true)
            }
        };
        // Mirror DnsService's stale owned-record cleanup when the desired
        // fqdn/domain moved.
        if let Some(previous) = previous {
            if previous.owned
                && !previous.record_id.is_empty()
                && previous.record_id != state.record_id
            {
                let before = inner.records.len();
                inner
                    .records
                    .retain(|record| record.id != previous.record_id);
                if inner.records.len() != before {
                    inner.deletes += 1;
                }
            }
        }
        let pending_refresh = previous.is_some_and(|prev| {
            prev.refresh_pending
                && prev.owned
                && !prev.record_id.is_empty()
                && prev.record_id == state.record_id
                && prev.fqdn.eq_ignore_ascii_case(&state.fqdn)
                && prev.base_domain.eq_ignore_ascii_case(&state.base_domain)
                && prev.provider == state.provider
                && prev.zone.eq_ignore_ascii_case(&state.zone)
        });
        if (changed || pending_refresh) && self.fail_refresh.load(Ordering::SeqCst) {
            state.status = "error".into();
            state.error = "zone refresh failed".into();
            state.refresh_pending = true;
            state.updated_at = Some(Utc::now());
        }
        state
    }
}

#[async_trait::async_trait]
impl crate::dnsrecords::ManagementDns for FakeManagementDns {
    async fn reconcile_management_record(
        &self,
        base_domain: &str,
        fqdn: &str,
        ip: &str,
        previous: Option<&DnsState>,
    ) -> DnsState {
        let delay = *self.delay_ms.lock().unwrap();
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active.fetch_max(active, Ordering::SeqCst);
        self.entered.notify_one();
        if let Some(ms) = delay {
            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
        }
        let state = self.reconcile_inner(base_domain, fqdn, ip, previous);
        self.active.fetch_sub(1, Ordering::SeqCst);
        state
    }

    async fn reconcile_public_cname(
        &self,
        _base_domain: &str,
        _fqdn: &str,
        previous: Option<&DnsState>,
    ) -> Option<DnsState> {
        previous.cloned()
    }

    async fn delete_public_cname(&self, _state: &mut DnsState) -> Result<(), String> {
        Ok(())
    }

    async fn delete_management_record(&self, state: &mut DnsState) -> Result<(), String> {
        let mut errors = Vec::new();
        let live = state.clone();
        if state.refresh_pending && !(state.owned && !state.record_id.is_empty()) {
            if self.fail_refresh.load(Ordering::SeqCst) {
                state.status = "error".into();
                state.error = "zone refresh failed".into();
                errors.push("zone refresh failed".to_string());
            } else {
                state.refresh_pending = false;
                state.status = "ok".into();
                state.error.clear();
            }
        }
        if state.owned && !state.record_id.is_empty() {
            match self.delete_record_entry(state) {
                Ok(()) => {
                    state.owned = false;
                    state.record_id.clear();
                    state.refresh_pending = false;
                }
                Err(e) => {
                    if e.starts_with(crate::dnsrecords::RECORD_DELETED_REFRESH_PREFIX) {
                        state.owned = false;
                        state.record_id.clear();
                        state.refresh_pending = true;
                    }
                    errors.push(e);
                }
            }
        }
        let mut remaining = Vec::new();
        for pending in state.pending_cleanup_list() {
            if !pending.owned || pending.record_id.is_empty() {
                continue;
            }
            if !live.record_id.is_empty() && live.same_record_identity(&pending) {
                continue;
            }
            if let Err(e) = self.delete_record_entry(&pending) {
                errors.push(format!("{}: {e}", pending.fqdn));
                remaining.push(pending);
            }
        }
        *state = state.clone().with_pending_cleanup(remaining);
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

impl FakeManagementDns {
    fn delete_record_entry(&self, state: &DnsState) -> Result<(), String> {
        if self.fail_delete.load(Ordering::SeqCst) {
            return Err("provider delete failed".into());
        }
        if !state.owned || state.record_id.is_empty() {
            return Ok(());
        }
        let provider = {
            let provider = self.provider.lock().unwrap().clone();
            if provider.is_empty() {
                "ovh".to_string()
            } else {
                provider
            }
        };
        if !state.provider.is_empty()
            && state.provider != provider
            && state.credentials_secret.is_empty()
        {
            return Err(format!(
                "provider mismatch: refusing to delete record {} with provider {:?}: the domain now uses {:?}",
                state.record_id, state.provider, provider
            ));
        }
        if let Some(observer) = self.delete_observer.lock().unwrap().clone() {
            observer();
        }
        let mut inner = self.inner.lock().unwrap();
        let before = inner.records.len();
        inner
            .records
            .retain(|record| !(record.id == state.record_id && record.owned));
        if inner.records.len() != before {
            inner.deletes += 1;
            inner.events.push(format!("delete:{}", state.record_id));
        }
        if self.fail_refresh.load(Ordering::SeqCst) {
            return Err(format!(
                "{}simulated refresh failure",
                crate::dnsrecords::RECORD_DELETED_REFRESH_PREFIX
            ));
        }
        Ok(())
    }
}

#[derive(Default)]
struct FakeSso {
    calls: StdMutex<Vec<(Vec<String>, Vec<String>)>>,
    attempts: AtomicUsize,
    fail_sync: AtomicBool,
}

impl FakeSso {
    fn last(&self) -> Option<(Vec<String>, Vec<String>)> {
        self.calls.lock().unwrap().last().cloned()
    }
    fn attempts(&self) -> usize {
        self.attempts.load(Ordering::SeqCst)
    }
    fn set_fail(&self, fail: bool) {
        self.fail_sync.store(fail, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl crate::authelia::Syncer for FakeSso {
    async fn sync(&self, domains: &[String], raw_hosts: &[String]) -> Result<(), String> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        if self.fail_sync.load(Ordering::SeqCst) {
            return Err("simulated Authelia sync failure".into());
        }
        self.calls
            .lock()
            .unwrap()
            .push((domains.to_vec(), raw_hosts.to_vec()));
        Ok(())
    }
    async fn sync_notifier(&self, _fragment: &str) -> Result<(), String> {
        Ok(())
    }
}

fn state_with_sso(node: Arc<FakeNode>, keys: Arc<FakeKeys>, sso: Arc<FakeSso>) -> Arc<AppState> {
    let mut state = AppState::for_test("test-secret");
    state.node_settings = Arc::new(SettingsStore::new(""));
    state.remote_access = Manager::new(node, keys, "");
    state.sso = Some(sso as Arc<dyn crate::authelia::Syncer>);
    Arc::new(state)
}

fn state_with_domains_store(
    node: Arc<FakeNode>,
    keys: Arc<FakeKeys>,
    kube: Option<Arc<crate::kube::Client>>,
    domains: Arc<crate::certs::Store>,
) -> Arc<AppState> {
    let mut state = AppState::for_test("test-secret");
    state.node_settings = Arc::new(SettingsStore::new(""));
    state.remote_access = Manager::new(node, keys, "");
    state.kube = kube;
    state.domains = domains;
    Arc::new(state)
}

fn state_with_sso_path(
    node: Arc<FakeNode>,
    keys: Arc<FakeKeys>,
    path: &str,
    sso: Arc<FakeSso>,
) -> Arc<AppState> {
    let mut state = AppState::for_test("test-secret");
    state.node_settings = Arc::new(SettingsStore::new(""));
    state.remote_access = Manager::new(node, keys, path);
    state.sso = Some(sso as Arc<dyn crate::authelia::Syncer>);
    Arc::new(state)
}

fn install_secret_kubectl(
    dir: &std::path::Path,
) -> (
    Arc<crate::kube::Client>,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let script = dir.join("kubectl");
    let log = dir.join("kubectl.log");
    let secret = dir.join("secret.json");
    let fail = dir.join("fail_apply");
    let content = format!(
        r#"#!/bin/sh
LOG='{log}'
SECRET='{secret}'
FAIL='{fail}'
cmd="$1"
body=''
if [ "$cmd" = apply ]; then body=$(cat); fi
printf 'CMD %s\n' "$*" >> "$LOG"
if [ -n "$body" ]; then printf 'BODY %s\n' "$body" >> "$LOG"; fi
if [ "$cmd" = get ] && [ "$2" = secret ]; then
  if [ -f "$SECRET" ]; then cat "$SECRET"; exit 0; else echo NotFound >&2; exit 1; fi
fi
if [ "$cmd" = apply ]; then
  if [ -f "$FAIL" ]; then rm -f "$FAIL"; echo 'injected apply failure' >&2; exit 1; fi
  case "$body" in
    *'"resourceVersion":'*|*'"uid":'*|*'"creationTimestamp":'*|*'"managedFields":'*)
      echo 'the object has been modified; please apply your changes to the latest version' >&2
      exit 1
      ;;
  esac
  case "$body" in *'"kind":"Secret"'*) printf '%s' "$body" > "$SECRET" ;; esac
  echo '{{}}'; exit 0
fi
if [ "$cmd" = delete ] && [ "$2" = secret ]; then rm -f "$SECRET"; echo '{{}}'; exit 0; fi
echo '{{}}'; exit 0
"#,
        log = log.display(),
        secret = secret.display(),
        fail = fail.display()
    );
    std::fs::write(&script, content).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    (
        Arc::new(crate::kube::Client::with_binary(
            script.to_string_lossy().to_string(),
            "naslos-apps",
        )),
        log,
        secret,
        fail,
    )
}

const OLD_SECRET_FIXTURE: &str = r#"{"apiVersion":"v1","kind":"Secret","metadata":{"name":"naslos-domain-example-test-creds","namespace":"naslos-apps","uid":"abc-123","resourceVersion":"42","creationTimestamp":"2026-12-27T00:00:00Z","managedFields":[{"manager":"kubectl"}],"labels":{"app":"naslos"},"annotations":{"naslos.io/keep":"yes"}},"type":"Opaque","data":{"applicationKey":"b2xkLWtleQ=="}}"#;
const OLD_KEY_BASE64: &str = "b2xkLWtleQ==";

fn secret_data_key(path: &std::path::Path) -> Option<String> {
    let value: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    value
        .get("data")?
        .get("applicationKey")?
        .as_str()
        .map(str::to_string)
}

fn secret_apply_bodies(log: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.strip_prefix("BODY ").map(str::to_string))
        .filter(|body| body.contains("\"kind\":\"Secret\""))
        .collect()
}

fn state_with_kube(
    node: Arc<FakeNode>,
    keys: Arc<FakeKeys>,
    kube: Arc<crate::kube::Client>,
) -> Arc<AppState> {
    let mut state = AppState::for_test("test-secret");
    state.node_settings = Arc::new(SettingsStore::new(""));
    state.remote_access = Manager::new(node, keys, "");
    state.kube = Some(kube);
    Arc::new(state)
}

fn set_fake_dns(state: &Arc<AppState>, fake: Arc<FakeManagementDns>) {
    state
        .remote_access
        .set_management_dns(fake as Arc<dyn crate::dnsrecords::ManagementDns>);
}

fn dns_state_fixture(
    fqdn: &str,
    zone: &str,
    record_id: &str,
    owned: bool,
    base_domain: &str,
    credentials_secret: &str,
) -> DnsState {
    DnsState {
        fqdn: fqdn.to_string(),
        target: "100.64.7.9".to_string(),
        provider: "ovh".to_string(),
        zone: zone.to_string(),
        record_id: record_id.to_string(),
        owned,
        status: "ok".to_string(),
        error: String::new(),
        updated_at: Some(Utc::now()),
        base_domain: base_domain.to_string(),
        credentials_secret: credentials_secret.to_string(),
        provider_config: Default::default(),
        refresh_pending: false,
        pending_cleanup: None,
    }
}

async fn connect_and_tick(state: &Arc<AppState>, node: &Arc<FakeNode>) {
    put(state, put_request(KEY, None, false)).await.unwrap();
    node.set_live(runnable_services(), wt0_addresses());
    tick(state).await;
}

#[tokio::test]
async fn management_dns_creates_on_connect_updates_on_ip_change_and_deletes_on_disconnect() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("remote-access.json").display().to_string();
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with_path(node.clone(), keys.clone(), &path);
    let fake = Arc::new(FakeManagementDns::default());
    set_fake_dns(&state, fake.clone());
    add_dns_domain(&state, "example.test");

    // No record before connecting.
    put(&state, put_request(KEY, None, false)).await.unwrap();
    tick(&state).await;
    let (creates, updates, deletes, reconciles) = fake.counts();
    assert_eq!((creates, updates, deletes, reconciles), (0, 0, 0, 0));
    assert!(state.remote_access.dns_state().is_none());

    // Connect: authority nas.example.test A 100.64.7.9.
    node.set_live(runnable_services(), wt0_addresses());
    tick(&state).await;
    let created = state.remote_access.dns_state().expect("A record state");
    assert_eq!(created.fqdn, "nas.example.test");
    assert_eq!(created.target, "100.64.7.9");
    assert_eq!(created.record_id, "1");
    assert!(created.owned);
    assert_eq!(created.status, "ok");
    let (creates, updates, _, _) = fake.counts();
    assert_eq!((creates, updates), (1, 0));

    // Persisted ownership state survives a restart.
    let reloaded = Manager::new(node.clone(), keys.clone(), &path);
    assert_eq!(
        reloaded.dns_state().map(|s| s.record_id.clone()),
        Some("1".to_string())
    );

    // IP change (re-enrolment / different account range) updates the record.
    node.set_live(
        runnable_services(),
        vec![json!({
            "metadata": { "id": "wt0" },
            "spec": { "linkName": "wt0", "address": "100.64.9.10/16" }
        })],
    );
    tick(&state).await;
    let moved = state.remote_access.dns_state().expect("A record state");
    assert_eq!(moved.target, "100.64.9.10");
    assert_eq!(moved.record_id, "1");
    assert_eq!(fake.target().as_deref(), Some("100.64.9.10"));
    let (_, updates, _, _) = fake.counts();
    assert_eq!(updates, 1);

    // Disconnect while remote access is still enabled removes the owned
    // record and reports no address.
    node.set_live(Vec::new(), Vec::new());
    tick(&state).await;
    assert!(state.remote_access.dns_state().is_none());
    let (_, _, deletes, _) = fake.counts();
    assert_eq!(deletes, 1);
    assert_eq!(fake.target(), None);
    let view = super::status(&state).await.unwrap();
    assert!(view.enabled);
    assert!(!view.connected);
    assert_eq!(view.managed_domain.as_deref(), Some("example.test"));
    assert_eq!(
        view.management_hostname.as_deref(),
        Some("nas.example.test")
    );
    assert_eq!(view.dashboard_url, None);
    assert_eq!(view.management_dns, None);

    // Reconnect recreates it.
    node.set_live(runnable_services(), wt0_addresses());
    tick(&state).await;
    assert_eq!(
        state.remote_access.dns_state().unwrap().target,
        "100.64.7.9"
    );
    let (creates, _, _, _) = fake.counts();
    assert_eq!(creates, 2);
}

#[tokio::test]
async fn management_dns_is_never_created_without_a_managed_domain_and_offers_ip_rescue() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys);
    let fake = Arc::new(FakeManagementDns::default());
    set_fake_dns(&state, fake.clone());

    connect_and_tick(&state, &node).await;
    let (creates, updates, deletes, reconciles) = fake.counts();
    assert_eq!((creates, updates, deletes, reconciles), (0, 0, 0, 0));
    assert!(state.remote_access.dns_state().is_none());

    let view = super::status(&state).await.unwrap();
    assert_eq!(view.managed_domain, None);
    assert_eq!(view.management_hostname, None);
    assert_eq!(view.management_dns, None);
    assert_eq!(view.dashboard_url.as_deref(), Some("https://100.64.7.9"));
    assert_eq!(
        view.rescue_dashboard_url.as_deref(),
        Some("https://100.64.7.9")
    );

    // A provider the platform cannot manage DNS with is also "no managed
    // domain" for N3: it must never publish a record.
    state
        .domains
        .upsert(Domain {
            base_domain: "unmanaged.example.test".into(),
            dns_provider: "rfc2136".into(),
            sso: true,
            primary: true,
            ..Default::default()
        })
        .unwrap();
    tick(&state).await;
    assert!(state.remote_access.dns_state().is_none());
    assert_eq!(fake.counts().3, 0);
    let view = super::status(&state).await.unwrap();
    assert_eq!(view.managed_domain, None);
    assert_eq!(view.dashboard_url.as_deref(), Some("https://100.64.7.9"));
}

#[tokio::test]
async fn management_dns_adopts_without_deleting_and_surfaces_conflicts_and_errors() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys);
    add_dns_domain(&state, "example.test");

    // Pre-existing matching A record is adopted (owned=false) and never
    // deleted on disconnect.
    let fake = FakeManagementDns::with_existing("nas.example.test", "100.64.7.9", false);
    set_fake_dns(&state, fake.clone());
    connect_and_tick(&state, &node).await;
    let adopted = state.remote_access.dns_state().expect("adopted state");
    assert!(!adopted.owned);
    assert_eq!(adopted.record_id, "99");
    let view = super::status(&state).await.unwrap();
    assert_eq!(
        view.dashboard_url.as_deref(),
        Some("https://nas.example.test")
    );
    node.set_live(Vec::new(), Vec::new());
    tick(&state).await;
    assert!(state.remote_access.dns_state().is_none());
    let (_, _, deletes, _) = fake.counts();
    assert_eq!(deletes, 0, "an adopted record must never be deleted");

    // A conflicting unowned record is reported as a DNS error and left alone.
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys);
    add_dns_domain(&state, "example.test");
    let fake = FakeManagementDns::with_existing("nas.example.test", "100.64.7.99", false);
    set_fake_dns(&state, fake.clone());
    connect_and_tick(&state, &node).await;
    let failed = state.remote_access.dns_state().expect("error state");
    assert_eq!(failed.status, "error");
    assert!(failed.error.contains("different A record"));
    assert_eq!(fake.target().as_deref(), Some("100.64.7.99"));
    let view = super::status(&state).await.unwrap();
    assert_eq!(
        view.management_dns.as_ref().map(|d| d.status.as_str()),
        Some("error")
    );

    // Provider failures surface in status and retry on the poll cadence.
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys);
    add_dns_domain(&state, "example.test");
    let failing = Arc::new(FakeManagementDns::default());
    failing.fail_reconcile.store(true, Ordering::SeqCst);
    set_fake_dns(&state, failing.clone());
    put(&state, put_request(KEY, None, false)).await.unwrap();
    node.set_live(runnable_services(), wt0_addresses());
    tick(&state).await;
    let view = super::status(&state).await.unwrap();
    let dns = view.management_dns.expect("failed DNS state");
    assert_eq!(dns.status, "error");
    assert!(dns.error.contains("provider rejected"));
    failing.fail_reconcile.store(false, Ordering::SeqCst);
    tick(&state).await;
    let view = super::status(&state).await.unwrap();
    assert_eq!(
        view.management_dns.as_ref().map(|d| d.status.as_str()),
        Some("ok")
    );
}

#[tokio::test]
async fn delete_removes_the_owned_management_dns_record_and_retries_on_failure() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys);
    add_dns_domain(&state, "example.test");
    let fake = Arc::new(FakeManagementDns::default());
    set_fake_dns(&state, fake.clone());
    connect_and_tick(&state, &node).await;
    assert!(state.remote_access.dns_state().is_some());

    // A failed delete leaves the owned state (with the error surfaced) so the
    // disabled poll/delete retry can remove it later.
    fake.fail_delete.store(true, Ordering::SeqCst);
    let view = delete(&state).await.unwrap();
    assert!(!view.enabled);
    let failed = view.management_dns.expect("error state retained");
    assert_eq!(failed.status, "error");
    assert!(failed.error.contains("provider delete failed"));
    assert!(failed.owned);

    fake.fail_delete.store(false, Ordering::SeqCst);
    node.set_live(Vec::new(), Vec::new());
    tick(&state).await;
    assert!(state.remote_access.dns_state().is_none());
    let (_, _, deletes, _) = fake.counts();
    assert_eq!(deletes, 1);
}

#[tokio::test]
async fn management_dns_publishes_only_the_nas_a_record() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys);
    add_dns_domain(&state, "example.test");
    let fake = Arc::new(FakeManagementDns::default());
    set_fake_dns(&state, fake.clone());
    connect_and_tick(&state, &node).await;
    let state_view = state.remote_access.dns_state().expect("record state");
    assert_eq!(state_view.fqdn, "nas.example.test");
    assert_eq!(state_view.provider, "ovh");
    // The remote-access reconciler never writes an app/Private hostname; only
    // the single management A record at nas.<domain>.
    assert_eq!(fake.requested_fqdns(), vec!["nas.example.test".to_string()]);
    node.set_live(Vec::new(), Vec::new());
    tick(&state).await;
    assert!(state.remote_access.dns_state().is_none());
    assert_eq!(fake.requested_fqdns(), vec!["nas.example.test".to_string()]);
}

#[tokio::test]
async fn unloaded_node_settings_never_tear_down_live_remote_services() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let mut state = AppState::for_test("test-secret");
    state.node_settings = Arc::new(SettingsStore::new(""));
    state.remote_access = Manager::new(node.clone(), keys, "");
    let mut state = Arc::new(state);
    add_dns_domain(&state, "example.test");
    state
        .node_settings
        .update_remote_access(RemoteAccessSettings {
            enabled: true,
            management_url: DEFAULT_MANAGEMENT_URL.to_string(),
            ..Default::default()
        })
        .unwrap();
    let fake = Arc::new(FakeManagementDns::default());
    set_fake_dns(&state, fake.clone());

    // Establish the live DNS record while settings are loaded.
    reconcile_remote_services(&state, true, Some("100.64.7.9")).await;
    let counts_before = fake.counts();
    assert_eq!(counts_before.0, 1, "the live record was created");
    assert!(fake.target().is_some());
    let patches_before = node.patches().len();

    // A corrupt node-settings file fails to load and reads as enabled:false.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("node-settings.json");
    std::fs::write(&path, b"{not json").unwrap();
    Arc::get_mut(&mut state).unwrap().node_settings =
        Arc::new(SettingsStore::new(path.to_str().unwrap()));
    assert!(!state.node_settings.loaded());

    reconcile_remote_services(&state, false, None).await;
    assert_eq!(
        fake.counts(),
        counts_before,
        "an unloaded node-settings store must not delete live DNS records"
    );
    assert!(fake.target().is_some(), "the live DNS record must survive");
    assert_eq!(
        node.patches().len(),
        patches_before,
        "certSANs must not be rewritten from default settings"
    );
    assert!(
        state.remote_access.dns_state().is_some(),
        "the recorded DNS state must be preserved"
    );
}

#[tokio::test]
async fn status_is_read_only_and_does_not_trigger_dns_reconcile() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys);
    let fake = Arc::new(FakeManagementDns::default());
    set_fake_dns(&state, fake.clone());
    add_dns_domain(&state, "example.test");
    put(&state, put_request(KEY, None, false)).await.unwrap();
    node.set_live(runnable_services(), wt0_addresses());

    // A GET that sees enabled+connected must stay read-only: it returns the
    // current address/rescue but does not write DNS or routes before the poll.
    let view = super::status(&state).await.unwrap();
    assert!(view.enabled);
    assert!(view.connected);
    assert_eq!(fake.counts().3, 0, "status must not reconcile DNS");
    assert!(state.remote_access.dns_state().is_none());
    assert!(view.management_dns.is_none());

    tick(&state).await;
    assert!(state.remote_access.dns_state().is_some());
    assert_eq!(fake.counts().0, 1);
}

#[tokio::test]
async fn overlapping_reconciles_are_serialized_into_one_create() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys);
    add_dns_domain(&state, "example.test");
    state
        .node_settings
        .update_remote_access(RemoteAccessSettings {
            enabled: true,
            management_url: DEFAULT_MANAGEMENT_URL.to_string(),
            ..Default::default()
        })
        .unwrap();
    let fake = Arc::new(FakeManagementDns::default());
    fake.set_delay(60);
    set_fake_dns(&state, fake.clone());

    let (_, _) = tokio::join!(
        reconcile_remote_services(&state, true, Some("100.64.7.9")),
        reconcile_remote_services(&state, true, Some("100.64.7.9")),
    );
    assert_eq!(fake.max_concurrent(), 1, "reconciles must be serialized");
    assert_eq!(fake.counts().0, 1, "only one A record creation");
    assert_eq!(
        state.remote_access.dns_state().unwrap().fqdn,
        "nas.example.test"
    );
}

#[tokio::test]
async fn delete_serializes_with_inflight_reconcile_and_stale_live_cannot_recreate() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys);
    add_dns_domain(&state, "example.test");
    state
        .node_settings
        .update_remote_access(RemoteAccessSettings {
            enabled: true,
            management_url: DEFAULT_MANAGEMENT_URL.to_string(),
            ..Default::default()
        })
        .unwrap();
    let fake = Arc::new(FakeManagementDns::default());
    fake.set_delay(80);
    set_fake_dns(&state, fake.clone());
    node.set_live(runnable_services(), wt0_addresses());

    let reconcile_state = state.clone();
    let in_flight = tokio::spawn(async move {
        reconcile_remote_services(&reconcile_state, true, Some("100.64.7.9")).await
    });
    fake.entered.notified().await;
    let delete_state = state.clone();
    let deleting = tokio::spawn(async move { delete(&delete_state).await });
    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    in_flight.await.unwrap();
    let view = deleting.await.unwrap().unwrap();
    assert!(!view.enabled);
    assert!(state.remote_access.dns_state().is_none());
    let creates = fake.counts().0;
    let deletes = fake.counts().2;
    assert_eq!(creates, 1);
    assert_eq!(
        deletes, 1,
        "delete can't delete before the in-flight create"
    );

    // The live node still shows connected: a subsequent status GET (read-only)
    // and the disabled poll must not recreate the record.
    let view = super::status(&state).await.unwrap();
    assert!(!view.enabled);
    assert_eq!(view.dashboard_url, None);
    assert!(state.remote_access.dns_state().is_none());
    tick(&state).await;
    assert!(state.remote_access.dns_state().is_none());
    assert_eq!(fake.counts().0, creates);
}

#[tokio::test]
async fn raw_netbird_ip_is_wired_into_authelia_and_removed_on_disconnect() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let sso = Arc::new(FakeSso::default());
    let state = state_with_sso(node.clone(), keys, sso.clone());
    add_dns_domain(&state, "example.test");
    connect_and_tick(&state, &node).await;
    let (domains, raw_hosts) = sso.last().expect("Authelia sync on connect");
    assert!(domains.contains(&"example.test".to_string()));
    assert_eq!(raw_hosts, vec!["100.64.7.9".to_string()]);

    node.set_live(
        runnable_services(),
        vec![json!({
            "metadata": { "id": "wt0" },
            "spec": { "linkName": "wt0", "address": "100.64.9.10/16" }
        })],
    );
    tick(&state).await;
    assert_eq!(
        sso.last().unwrap().1,
        vec!["100.64.9.10".to_string()],
        "an IP change updates the raw-IP Authelia host"
    );

    node.set_live(Vec::new(), Vec::new());
    tick(&state).await;
    assert!(sso.last().unwrap().1.is_empty(), "disconnect removes it");
}

fn domain_put_request(domain: Value) -> axum::body::Body {
    axum::body::Body::from(domain.to_string())
}

async fn put_domain(state: &Arc<AppState>, domain: Value) -> axum::http::StatusCode {
    crate::server::domains::domain_detail_put(
        axum::extract::State(state.clone()),
        axum::extract::Path("example.test".to_string()),
        domain_put_request(domain),
    )
    .await
    .status()
}

#[tokio::test]
async fn provider_change_deletes_the_old_owned_record_before_overwriting() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys);
    state
        .domains
        .upsert(Domain {
            base_domain: "example.test".into(),
            dns_provider: "ovh".into(),
            credentials_secret: "naslos-domain-example-test-creds".into(),
            sso: true,
            primary: true,
            ..Default::default()
        })
        .unwrap();
    let fake = Arc::new(FakeManagementDns::default());
    set_fake_dns(&state, fake.clone());
    connect_and_tick(&state, &node).await;
    assert!(state.remote_access.dns_state().is_some());
    assert_eq!(
        fake.target_for("nas.example.test").as_deref(),
        Some("100.64.7.9")
    );

    // Failure to remove the old owned record aborts with 502 before the
    // provider/credentials are overwritten.
    fake.fail_delete.store(true, Ordering::SeqCst);
    let switch = json!({
        "baseDomain": "example.test",
        "dnsProvider": "cloudflare",
        "credentialsSecret": "naslos-domain-example-test-creds",
        "providerConfig": { "proxied": "true" },
        "environment": "staging"
    });
    assert_eq!(
        put_domain(&state, switch.clone()).await,
        axum::http::StatusCode::BAD_GATEWAY
    );
    assert_eq!(
        state.domains.get("example.test").unwrap().dns_provider,
        "ovh",
        "provider must not be overwritten on cleanup failure"
    );
    assert!(state.remote_access.dns_state().is_some());

    // Retry succeeds: old ovh record is deleted, cloudflare domain stored and
    // the connected poll creates the new record through the new provider.
    fake.fail_delete.store(false, Ordering::SeqCst);
    fake.set_provider("cloudflare");
    assert_eq!(put_domain(&state, switch).await, axum::http::StatusCode::OK);
    assert_eq!(
        state.domains.get("example.test").unwrap().dns_provider,
        "cloudflare"
    );
    let (creates, _, deletes, _) = fake.counts();
    assert_eq!(deletes, 1);
    assert_eq!(
        creates, 2,
        "exactly one record recreated for the new provider"
    );
    let recreated = state.remote_access.dns_state().expect("recreated state");
    assert_eq!(recreated.provider, "cloudflare");
    assert_eq!(recreated.credentials_secret, "fake-creds");
    assert_eq!(recreated.target, "100.64.7.9");
    assert_eq!(
        fake.target_for("nas.example.test").as_deref(),
        Some("100.64.7.9")
    );
}

#[tokio::test]
async fn provider_change_to_an_unsupported_provider_and_domain_move_cleanup() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys);
    state
        .domains
        .upsert(Domain {
            base_domain: "example.test".into(),
            dns_provider: "cloudflare".into(),
            credentials_secret: "naslos-domain-example-test-creds".into(),
            provider_config: std::collections::HashMap::from([(
                "proxied".to_string(),
                "true".to_string(),
            )]),
            sso: true,
            primary: true,
            ..Default::default()
        })
        .unwrap();
    let fake = Arc::new(FakeManagementDns::default());
    fake.set_provider("cloudflare");
    set_fake_dns(&state, fake.clone());
    connect_and_tick(&state, &node).await;
    assert_eq!(
        fake.target_for("nas.example.test").as_deref(),
        Some("100.64.7.9")
    );

    // Cloudflare -> an unsupported provider is REJECTED before any DNS or
    // Secret mutation: the live record and state stay intact.
    let unsupported = json!({
        "baseDomain": "example.test",
        "dnsProvider": "not-a-provider",
        "environment": "staging"
    });
    assert_eq!(
        put_domain(&state, unsupported).await,
        axum::http::StatusCode::BAD_REQUEST
    );
    assert!(state.remote_access.dns_state().is_some());
    assert_eq!(
        fake.target_for("nas.example.test").as_deref(),
        Some("100.64.7.9")
    );
    assert_eq!(fake.counts().2, 0, "rejected update must not delete DNS");

    // Domain move: reconnect creates a record, then selection moves to a new
    // managed domain; the old owned record is deleted with its own identity.
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys);
    state
        .domains
        .upsert(Domain {
            base_domain: "old.example.test".into(),
            dns_provider: "ovh".into(),
            credentials_secret: "naslos-domain-old-example-test-creds".into(),
            sso: true,
            primary: true,
            ..Default::default()
        })
        .unwrap();
    let fake = Arc::new(FakeManagementDns::default());
    set_fake_dns(&state, fake.clone());
    connect_and_tick(&state, &node).await;
    assert!(fake.target_for("nas.old.example.test").is_some());

    state
        .domains
        .upsert(Domain {
            base_domain: "new.example.test".into(),
            dns_provider: "ovh".into(),
            credentials_secret: "naslos-domain-new-example-test-creds".into(),
            sso: true,
            primary: false,
            ..Default::default()
        })
        .unwrap();
    state
        .domains
        .update("old.example.test", |d| {
            d.primary = false;
            d.sso = false;
            d.updated_at = Some(chrono::Utc::now());
        })
        .unwrap();
    crate::remote_access::reconcile_now(&state).await;
    assert!(fake.target_for("nas.old.example.test").is_none());
    assert_eq!(
        fake.target_for("nas.new.example.test").as_deref(),
        Some("100.64.7.9")
    );
    let moved = state.remote_access.dns_state().unwrap();
    assert_eq!(moved.fqdn, "nas.new.example.test");
    assert_eq!(moved.base_domain, "new.example.test");
    assert_eq!(fake.counts().2, 1);
}

#[tokio::test]
async fn deleting_a_domain_aborts_on_dns_cleanup_failure_before_removal() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys);
    add_dns_domain(&state, "example.test");
    let fake = Arc::new(FakeManagementDns::default());
    set_fake_dns(&state, fake.clone());
    connect_and_tick(&state, &node).await;
    assert!(state.remote_access.dns_state().is_some());

    fake.fail_delete.store(true, Ordering::SeqCst);
    let response = crate::server::domains::domain_detail_delete(
        axum::extract::State(state.clone()),
        axum::extract::Path("example.test".to_string()),
    )
    .await;
    assert_eq!(response.status(), axum::http::StatusCode::BAD_GATEWAY);
    assert!(
        state.domains.get("example.test").is_ok(),
        "the domain record must survive a DNS cleanup failure"
    );
    let failed = state.remote_access.dns_state().expect("error retained");
    assert_eq!(failed.status, "error");
    assert!(failed.owned);

    fake.fail_delete.store(false, Ordering::SeqCst);
    let response = crate::server::domains::domain_detail_delete(
        axum::extract::State(state.clone()),
        axum::extract::Path("example.test".to_string()),
    )
    .await;
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    assert!(state.domains.get("example.test").is_err());
    assert!(state.remote_access.dns_state().is_none());
}

#[tokio::test]
async fn deleting_a_domain_recreates_management_dns_after_delete_refresh_failure() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys);
    add_dns_domain(&state, "example.test");
    let fake = Arc::new(FakeManagementDns::default());
    set_fake_dns(&state, fake.clone());
    connect_and_tick(&state, &node).await;
    assert_eq!(fake.counts().0, 1);
    assert!(fake.target_for("nas.example.test").is_some());

    // The provider delete removes the A record, but the zone refresh fails.
    // The handler must re-reconcile the management record on abort.
    fake.fail_refresh.store(true, Ordering::SeqCst);
    let response = crate::server::domains::domain_detail_delete(
        axum::extract::State(state.clone()),
        axum::extract::Path("example.test".to_string()),
    )
    .await;
    assert_eq!(response.status(), axum::http::StatusCode::BAD_GATEWAY);
    assert!(
        state.domains.get("example.test").is_ok(),
        "the domain record must survive the failed delete"
    );
    assert_eq!(
        fake.counts().0,
        2,
        "the deleted management A record must be recreated"
    );
    assert!(fake.target_for("nas.example.test").is_some());
    let restored = state.remote_access.dns_state().expect("recreated state");
    assert_eq!(restored.status, "error");
    assert!(restored.owned);
    assert!(restored.refresh_pending);

    fake.fail_refresh.store(false, Ordering::SeqCst);
    tick(&state).await;
    let recovered = state.remote_access.dns_state().expect("recovered state");
    assert_eq!(recovered.status, "ok");
    assert!(!recovered.refresh_pending);
    let response = crate::server::domains::domain_detail_delete(
        axum::extract::State(state.clone()),
        axum::extract::Path("example.test".to_string()),
    )
    .await;
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    assert!(state.domains.get("example.test").is_err());
}

#[tokio::test]
async fn management_dns_refresh_pending_cleanup_retries_on_poll() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys);
    add_dns_domain(&state, "example.test");
    let fake = Arc::new(FakeManagementDns::default());
    set_fake_dns(&state, fake.clone());
    connect_and_tick(&state, &node).await;
    assert_eq!(fake.counts().0, 1, "initial management A created");

    fake.fail_refresh.store(true, Ordering::SeqCst);
    node.set_live(Vec::new(), Vec::new());
    tick(&state).await;
    let failed = state.remote_access.dns_state().expect("error state");
    assert_eq!(failed.status, "error");
    assert!(failed.refresh_pending);
    assert!(!failed.owned);
    assert_eq!(fake.counts().2, 1, "one delete before refresh failed");

    // Next poll retries only the refresh: no second delete, error kept.
    tick(&state).await;
    let failed = state
        .remote_access
        .dns_state()
        .expect("error state retained");
    assert_eq!(failed.status, "error");
    assert!(failed.refresh_pending);
    assert_eq!(fake.counts().2, 1, "refresh retry must not delete again");

    fake.fail_refresh.store(false, Ordering::SeqCst);
    tick(&state).await;
    assert!(
        state.remote_access.dns_state().is_none(),
        "successful refresh retry clears the pending cleanup state"
    );
    assert_eq!(fake.counts().2, 1);
}

#[tokio::test]
async fn out_of_band_dns_delete_edit_and_conflict_are_detected_on_bounded_verify() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys);
    add_dns_domain(&state, "example.test");
    let fake = Arc::new(FakeManagementDns::default());
    set_fake_dns(&state, fake.clone());
    connect_and_tick(&state, &node).await;
    assert_eq!(fake.counts().0, 1);

    // Out-of-band delete: five polls use the fast path, the sixth verifies and
    // recreates the record.
    fake.external_delete("nas.example.test");
    for _ in 0..5 {
        tick(&state).await;
    }
    assert_eq!(fake.counts().0, 1, "not yet due");
    tick(&state).await;
    assert_eq!(fake.counts().0, 2, "verify cadence recreated the record");
    let recreated = state.remote_access.dns_state().unwrap();
    assert_eq!(recreated.status, "ok");
    assert_eq!(recreated.record_id, "2");

    // Out-of-band edit: the owned record's target is corrected back.
    fake.external_edit_target("nas.example.test", "100.64.7.99");
    for _ in 0..6 {
        tick(&state).await;
    }
    assert_eq!(
        fake.target_for("nas.example.test").as_deref(),
        Some("100.64.7.9")
    );
    assert_eq!(state.remote_access.dns_state().unwrap().status, "ok");

    // Out-of-band conflicting record: reported as an error and left untouched.
    fake.external_conflict("nas.example.test");
    for _ in 0..6 {
        tick(&state).await;
    }
    let failed = state.remote_access.dns_state().unwrap();
    assert_eq!(failed.status, "error");
    assert!(failed.error.contains("another DNS record"));
    assert!(
        fake.has_non_a("nas.example.test"),
        "conflict record left alone"
    );
    assert_eq!(
        fake.target_for("nas.example.test").as_deref(),
        Some("100.64.7.9")
    );
}

#[tokio::test]
async fn cert_san_uses_the_same_managed_domain_and_reconciles_domain_changes() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys);
    // An unmanaged primary domain must not win certSAN over the managed one.
    state
        .domains
        .upsert(Domain {
            base_domain: "unmanaged.example.test".into(),
            dns_provider: "rfc2136".into(),
            sso: true,
            primary: true,
            ..Default::default()
        })
        .unwrap();
    state
        .domains
        .upsert(Domain {
            base_domain: "managed.example.test".into(),
            dns_provider: "ovh".into(),
            sso: true,
            primary: false,
            ..Default::default()
        })
        .unwrap();
    put(&state, put_request(KEY, None, false)).await.unwrap();
    let first_patch = serde_json::from_str::<Value>(&node.patches()[0].patch).unwrap();
    let sans: Vec<&str> = first_patch["machine"]["certSANs"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(sans.contains(&"nas.managed.example.test"));
    assert!(!sans.contains(&"nas.unmanaged.example.test"));

    // Post-enrolment: promote the other managed domain so selection switches.
    state
        .domains
        .upsert(Domain {
            base_domain: "second.example.test".into(),
            dns_provider: "cloudflare".into(),
            sso: true,
            primary: false,
            ..Default::default()
        })
        .unwrap();
    // Promote second by demoting managed's sso flag so selection moves.
    state
        .domains
        .update("managed.example.test", |d| {
            d.sso = false;
            d.updated_at = Some(chrono::Utc::now());
        })
        .unwrap();
    node.set_live(runnable_services(), wt0_addresses());
    crate::remote_access::reconcile_now(&state).await;
    let cfg = MachineConfig::parse(&node.state.lock().unwrap().config).unwrap();
    assert!(cfg
        .cert_sans
        .iter()
        .any(|san| san.eq_ignore_ascii_case("nas.second.example.test")));
    assert!(!cfg
        .cert_sans
        .iter()
        .any(|san| san.eq_ignore_ascii_case("nas.managed.example.test")));

    // Provider downgrade to an unsupported provider removes the certSAN.
    state
        .domains
        .update("second.example.test", |d| {
            d.dns_provider = "rfc2136".into();
            d.updated_at = Some(chrono::Utc::now());
        })
        .unwrap();
    crate::remote_access::reconcile_now(&state).await;
    let cfg = MachineConfig::parse(&node.state.lock().unwrap().config).unwrap();
    assert!(!cfg
        .cert_sans
        .iter()
        .any(|san| san.eq_ignore_ascii_case("nas.second.example.test")));
    assert!(cfg
        .cert_sans
        .iter()
        .any(|san| san.eq_ignore_ascii_case("nas.managed.example.test")));

    // Downgrading the last managed domain removes the managed certSAN.
    state
        .domains
        .update("managed.example.test", |d| {
            d.dns_provider = "rfc2136".into();
            d.updated_at = Some(chrono::Utc::now());
        })
        .unwrap();
    crate::remote_access::reconcile_now(&state).await;
    let cfg = MachineConfig::parse(&node.state.lock().unwrap().config).unwrap();
    assert!(!cfg.cert_sans.iter().any(|san| san.starts_with("nas.")));
}

#[tokio::test]
async fn same_provider_credential_rotation_deletes_the_old_record_before_writing() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("kubectl");
    let log = dir.path().join("kubectl.log");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nLOG='{}'\nbody=''\nif [ \"$1\" = apply ]; then body=$(cat); fi\nprintf 'CMD %s\\n' \"$*\" >> \"$LOG\"\nif [ -n \"$body\" ]; then printf 'BODY %s\\n' \"$body\" >> \"$LOG\"; fi\nexit 0\n",
            log.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let kube = Arc::new(crate::kube::Client::with_binary(
        script.to_string_lossy().to_string(),
        "naslos-apps",
    ));
    let state = state_with_kube(node.clone(), keys, kube);
    state
        .domains
        .upsert(Domain {
            base_domain: "example.test".into(),
            dns_provider: "ovh".into(),
            credentials_secret: "naslos-domain-example-test-creds".into(),
            provider_config: std::collections::HashMap::from([(
                "endpoint".to_string(),
                "ovh-eu".to_string(),
            )]),
            sso: true,
            primary: true,
            ..Default::default()
        })
        .unwrap();
    let fake = Arc::new(FakeManagementDns::default());
    let seen_at_delete = Arc::new(StdMutex::new(String::new()));
    {
        let log = log.clone();
        let seen = seen_at_delete.clone();
        fake.set_delete_observer(Arc::new(move || {
            *seen.lock().unwrap() = std::fs::read_to_string(&log).unwrap_or_default();
        }));
    }
    set_fake_dns(&state, fake.clone());
    connect_and_tick(&state, &node).await;
    assert!(state.remote_access.dns_state().is_some());

    let rotation = json!({
        "baseDomain": "example.test",
        "dnsProvider": "ovh",
        "fields": {
            "applicationKey": "rotated-key",
            "applicationSecret": "rotated-secret",
            "consumerKey": "rotated-consumer"
        },
        "environment": "staging"
    });
    assert_eq!(
        put_domain(&state, rotation).await,
        axum::http::StatusCode::OK
    );
    let events = fake.events();
    let delete_at = events
        .iter()
        .position(|event| event.starts_with("delete:"))
        .expect("old record deleted on rotation");
    let last_create_at = events
        .iter()
        .rposition(|event| event.starts_with("create:"))
        .expect("new record created after rotation");
    assert!(
        delete_at < last_create_at,
        "rotation must delete the old record before writing/recreating: {events:?}"
    );
    let at_delete = seen_at_delete.lock().unwrap().clone();
    let final_log = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(
        !at_delete.contains("rotated-key"),
        "old record delete must happen before the rotated Secret is written: {at_delete}"
    );
    assert!(
        final_log.contains("rotated-key") && final_log.contains("apply"),
        "the rotated credentials were written after cleanup: {final_log}"
    );
    assert!(
        state
            .domains
            .get("example.test")
            .unwrap()
            .credentials_secret
            == "naslos-domain-example-test-creds"
    );
    assert!(state.remote_access.dns_state().is_some());
}

#[tokio::test]
async fn domain_scoped_cleanup_deletes_the_matching_pending_record() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node, keys);
    let fake = Arc::new(FakeManagementDns::default());
    set_fake_dns(&state, fake.clone());
    {
        let mut inner = fake.inner.lock().unwrap();
        inner.records.push(FakeDnsRecord {
            id: "21".into(),
            fqdn: "nas.new.example.test".into(),
            target: "100.64.7.9".into(),
            owned: true,
            record_type: "A".into(),
        });
        inner.records.push(FakeDnsRecord {
            id: "42".into(),
            fqdn: "nas.example.test".into(),
            target: "100.64.7.9".into(),
            owned: true,
            record_type: "A".into(),
        });
    }
    let live = dns_state_fixture(
        "nas.new.example.test",
        "new.example.test",
        "21",
        true,
        "new.example.test",
        "new-creds",
    );
    let pending = dns_state_fixture(
        "nas.example.test",
        "example.test",
        "42",
        true,
        "example.test",
        "old-creds",
    );
    state
        .remote_access
        .set_dns_state(Some(live.with_pending_cleanup(vec![pending])));

    crate::remote_access::remove_managed_dns_for_domain(&state, "example.test")
        .await
        .expect("pending cleanup succeeds");
    let saved = state.remote_access.dns_state().expect("live state kept");
    assert_eq!(saved.fqdn, "nas.new.example.test");
    assert_eq!(saved.record_id, "21");
    assert!(saved.pending_cleanup.is_none());
    assert!(fake.target_for("nas.example.test").is_none());
    assert_eq!(
        fake.target_for("nas.new.example.test").as_deref(),
        Some("100.64.7.9")
    );
    assert_eq!(fake.counts().2, 1, "only the pending record was deleted");
}

#[tokio::test]
async fn pending_cleanup_failure_aborts_the_credential_rewrite() {
    let dir = tempfile::tempdir().unwrap();
    let (kube, log, secret_file, _fail) = install_secret_kubectl(dir.path());
    std::fs::write(&secret_file, OLD_SECRET_FIXTURE).unwrap();
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with_kube(node, keys, kube);
    state
        .domains
        .upsert(Domain {
            base_domain: "example.test".into(),
            dns_provider: "ovh".into(),
            credentials_secret: "naslos-domain-example-test-creds".into(),
            provider_config: std::collections::HashMap::from([(
                "endpoint".to_string(),
                "ovh-eu".to_string(),
            )]),
            sso: true,
            primary: false,
            ..Default::default()
        })
        .unwrap();
    let fake = Arc::new(FakeManagementDns::default());
    set_fake_dns(&state, fake.clone());
    {
        let mut inner = fake.inner.lock().unwrap();
        inner.records.push(FakeDnsRecord {
            id: "21".into(),
            fqdn: "nas.new.example.test".into(),
            target: "100.64.7.9".into(),
            owned: true,
            record_type: "A".into(),
        });
        inner.records.push(FakeDnsRecord {
            id: "42".into(),
            fqdn: "nas.example.test".into(),
            target: "100.64.7.9".into(),
            owned: true,
            record_type: "A".into(),
        });
    }
    let live = dns_state_fixture(
        "nas.new.example.test",
        "new.example.test",
        "21",
        true,
        "new.example.test",
        "new-creds",
    );
    let pending = dns_state_fixture(
        "nas.example.test",
        "example.test",
        "42",
        true,
        "example.test",
        "naslos-domain-example-test-creds",
    );
    state
        .remote_access
        .set_dns_state(Some(live.with_pending_cleanup(vec![pending])));
    fake.fail_delete.store(true, Ordering::SeqCst);

    let rotation = json!({
        "baseDomain": "example.test",
        "dnsProvider": "ovh",
        "fields": {
            "applicationKey": "rotated-key",
            "applicationSecret": "rotated-secret",
            "consumerKey": "rotated-consumer"
        },
        "environment": "staging"
    });
    assert_eq!(
        put_domain(&state, rotation).await,
        axum::http::StatusCode::BAD_GATEWAY
    );
    let domain = state.domains.get("example.test").unwrap();
    assert_eq!(
        domain.provider_config.get("endpoint").map(String::as_str),
        Some("ovh-eu")
    );
    let saved = state.remote_access.dns_state().expect("state retained");
    assert_eq!(saved.fqdn, "nas.new.example.test");
    assert_eq!(saved.record_id, "21");
    assert_eq!(saved.status, "error");
    let remaining = saved.pending_cleanup_list();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].base_domain, "example.test");
    assert_eq!(remaining[0].record_id, "42");
    let written = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(
        !written.contains("rotated-key"),
        "pending cleanup failure must abort before the credential write: {written}"
    );
    assert_eq!(
        secret_data_key(&secret_file).as_deref(),
        Some(OLD_KEY_BASE64)
    );

    fake.fail_delete.store(false, Ordering::SeqCst);
    crate::remote_access::remove_managed_dns_for_domain(&state, "example.test")
        .await
        .expect("pending cleanup succeeds on retry");
    let saved = state.remote_access.dns_state().expect("live state kept");
    assert_eq!(saved.fqdn, "nas.new.example.test");
    assert_eq!(saved.record_id, "21");
    assert!(saved.pending_cleanup.is_none());
    assert!(fake.target_for("nas.example.test").is_none());
}

#[tokio::test]
async fn config_import_provider_change_cleans_up_before_overwrite() {
    let doc_for = |provider: &str| {
        json!({
            "kind": "naslos-config-export",
            "schemaVersion": 1,
            "generatedAt": "2026-11-22T00:00:00Z",
            "naslosVersion": "0.6.0",
            "baseDomain": "",
            "shares": [],
            "storageSchedules": [],
            "buddySchedules": [],
            "domains": [{
                "baseDomain": "example.test",
                "dnsProvider": provider,
                "providerConfig": { "proxied": "false" },
                "acmeEmail": "ops@example.test",
                "environment": "staging",
                "primary": false,
                "sso": true,
                "appRecordsDdnsEntry": null
            }],
            "ddnsEntries": [],
            "apps": [],
            "datasetRegistry": []
        })
    };
    // Success: old ovh record removed before the cloudflare domain overwrite.
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys);
    state
        .domains
        .upsert(Domain {
            base_domain: "example.test".into(),
            dns_provider: "ovh".into(),
            credentials_secret: "naslos-domain-example-test-creds".into(),
            provider_config: std::collections::HashMap::from([(
                "endpoint".to_string(),
                "ovh-eu".to_string(),
            )]),
            sso: true,
            primary: false,
            ..Default::default()
        })
        .unwrap();
    let fake = Arc::new(FakeManagementDns::default());
    set_fake_dns(&state, fake.clone());
    connect_and_tick(&state, &node).await;
    assert!(state.remote_access.dns_state().is_some());
    node.set_live(Vec::new(), Vec::new());
    let query = crate::server::config_import::ImportQuery {
        apply: Some("true".into()),
        confirm: "apply".into(),
    };
    let response = crate::server::config_import::import_bytes(
        &state,
        &query,
        doc_for("cloudflare").to_string().as_bytes(),
    )
    .await;
    assert!(response.status().is_success());
    assert_eq!(
        state.domains.get("example.test").unwrap().dns_provider,
        "cloudflare"
    );
    assert_eq!(fake.counts().2, 1, "old ovh record deleted");
    assert!(fake.target_for("nas.example.test").is_none());

    // Failure: cleanup failure keeps the old domain and retryable state.
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys);
    state
        .domains
        .upsert(Domain {
            base_domain: "example.test".into(),
            dns_provider: "ovh".into(),
            credentials_secret: "naslos-domain-example-test-creds".into(),
            provider_config: std::collections::HashMap::from([(
                "endpoint".to_string(),
                "ovh-eu".to_string(),
            )]),
            sso: true,
            primary: false,
            ..Default::default()
        })
        .unwrap();
    let fake = Arc::new(FakeManagementDns::default());
    set_fake_dns(&state, fake.clone());
    connect_and_tick(&state, &node).await;
    node.set_live(Vec::new(), Vec::new());
    fake.fail_delete.store(true, Ordering::SeqCst);
    let _ = crate::server::config_import::import_bytes(
        &state,
        &query,
        doc_for("cloudflare").to_string().as_bytes(),
    )
    .await;
    assert_eq!(
        state.domains.get("example.test").unwrap().dns_provider,
        "ovh",
        "failed cleanup must not overwrite the imported domain"
    );
    assert!(state.remote_access.dns_state().is_some());
    assert_eq!(state.remote_access.dns_state().unwrap().status, "error");
}

#[tokio::test]
async fn legacy_provider_mismatch_state_is_released_so_delete_is_not_blocked() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys);
    state
        .domains
        .upsert(Domain {
            base_domain: "example.test".into(),
            dns_provider: "cloudflare".into(),
            credentials_secret: "naslos-domain-example-test-creds".into(),
            sso: true,
            primary: true,
            ..Default::default()
        })
        .unwrap();
    let fake = Arc::new(FakeManagementDns::default());
    fake.set_provider("cloudflare");
    set_fake_dns(&state, fake.clone());
    state.remote_access.set_dns_state(Some(DnsState {
        fqdn: "nas.example.test".into(),
        target: "100.64.7.9".into(),
        provider: "ovh".into(),
        zone: "example.test".into(),
        record_id: "42".into(),
        owned: true,
        status: "ok".into(),
        error: String::new(),
        updated_at: Some(Utc::now()),
        base_domain: "example.test".into(),
        credentials_secret: String::new(),
        provider_config: Default::default(),
        refresh_pending: false,
        pending_cleanup: None,
    }));
    crate::remote_access::remove_managed_dns_records(&state)
        .await
        .expect("legacy mismatch must not permanently block DELETE");
    assert!(state.remote_access.dns_state().is_none());
}

#[tokio::test]
async fn raw_sso_sync_failures_retry_and_are_surfaced_for_connect_ip_change_and_disconnect() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let sso = Arc::new(FakeSso::default());
    let state = state_with_sso(node.clone(), keys, sso.clone());
    add_dns_domain(&state, "example.test");
    sso.set_fail(true);
    put(&state, put_request(KEY, None, false)).await.unwrap();
    node.set_live(runnable_services(), wt0_addresses());
    tick(&state).await;
    let view = super::status(&state).await.unwrap();
    assert!(view
        .management_authelia_error
        .as_deref()
        .is_some_and(|e| e.contains("simulated Authelia sync failure")));
    assert!(sso.last().is_none());
    let attempts = sso.attempts();
    sso.set_fail(false);
    tick(&state).await;
    let view = super::status(&state).await.unwrap();
    assert_eq!(view.management_authelia_error, None);
    assert_eq!(sso.last().unwrap().1, vec!["100.64.7.9".to_string()]);
    assert!(sso.attempts() > attempts, "failure must be retried");

    // IP change failure + retry.
    sso.set_fail(true);
    node.set_live(
        runnable_services(),
        vec![json!({
            "metadata": { "id": "wt0" },
            "spec": { "linkName": "wt0", "address": "100.64.9.10/16" }
        })],
    );
    tick(&state).await;
    assert!(super::status(&state)
        .await
        .unwrap()
        .management_authelia_error
        .is_some());
    sso.set_fail(false);
    tick(&state).await;
    assert_eq!(sso.last().unwrap().1, vec!["100.64.9.10".to_string()]);
    assert_eq!(
        super::status(&state)
            .await
            .unwrap()
            .management_authelia_error,
        None
    );

    // Disconnect removal failure + retry.
    sso.set_fail(true);
    node.set_live(Vec::new(), Vec::new());
    tick(&state).await;
    assert!(super::status(&state)
        .await
        .unwrap()
        .management_authelia_error
        .is_some());
    sso.set_fail(false);
    tick(&state).await;
    assert!(sso.last().unwrap().1.is_empty());
    assert_eq!(
        super::status(&state)
            .await
            .unwrap()
            .management_authelia_error,
        None
    );
}

#[tokio::test]
async fn preexisting_cert_san_is_never_claimed_or_removed() {
    let covered = MACHINE_CONFIG.replace(
        "    - 10.0.0.9\n",
        "    - 10.0.0.9\n    - nas.example.test\n",
    );
    let node = FakeNode::new(&covered);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys);
    add_dns_domain(&state, "example.test");
    put(&state, put_request(KEY, None, false)).await.unwrap();
    node.set_live(runnable_services(), wt0_addresses());
    tick(&state).await;
    assert!(
        state.remote_access.managed_cert_san().is_none(),
        "a pre-existing SAN must not be claimed as owned"
    );

    // Move to another managed domain: the new SAN is added, the pre-existing
    // one is left untouched.
    state
        .domains
        .upsert(Domain {
            base_domain: "second.example.test".into(),
            dns_provider: "ovh".into(),
            sso: true,
            primary: false,
            ..Default::default()
        })
        .unwrap();
    state
        .domains
        .update("example.test", |d| {
            d.primary = false;
            d.sso = false;
            d.updated_at = Some(chrono::Utc::now());
        })
        .unwrap();
    crate::remote_access::reconcile_now(&state).await;
    let cfg = MachineConfig::parse(&node.state.lock().unwrap().config).unwrap();
    assert!(cfg
        .cert_sans
        .iter()
        .any(|san| san.eq_ignore_ascii_case("nas.example.test")));
    assert!(cfg
        .cert_sans
        .iter()
        .any(|san| san.eq_ignore_ascii_case("nas.second.example.test")));

    // Disabling removes only the SAN we added; the pre-existing SAN survives.
    crate::remote_access::delete(&state).await.unwrap();
    let cfg = MachineConfig::parse(&node.state.lock().unwrap().config).unwrap();
    assert!(cfg
        .cert_sans
        .iter()
        .any(|san| san.eq_ignore_ascii_case("nas.example.test")));
    assert!(!cfg
        .cert_sans
        .iter()
        .any(|san| san.eq_ignore_ascii_case("nas.second.example.test")));
}

#[tokio::test]
async fn cert_san_is_reverified_and_repaired_after_out_of_band_removal() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys);
    add_dns_domain(&state, "example.test");
    connect_and_tick(&state, &node).await;
    assert!(state.remote_access.managed_cert_san().is_some());
    let cfg = MachineConfig::parse(&node.state.lock().unwrap().config).unwrap();
    assert!(cfg
        .cert_sans
        .iter()
        .any(|san| san.eq_ignore_ascii_case("nas.example.test")));
    let patches_before = node.patches().len();

    // Out-of-band removal of the SAN from the machine config.
    node.set_config(MACHINE_CONFIG);
    for _ in 0..super::CERT_SAN_VERIFY_INTERVAL_POLLS {
        tick(&state).await;
    }
    let cfg = MachineConfig::parse(&node.state.lock().unwrap().config).unwrap();
    assert!(
        cfg.cert_sans
            .iter()
            .any(|san| san.eq_ignore_ascii_case("nas.example.test")),
        "bounded re-verify must repair the removed SAN"
    );
    assert!(node.patches().len() > patches_before);
}

#[tokio::test]
async fn watchdog_revert_serializes_against_reconcile_and_wins() {
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with(node.clone(), keys);
    add_dns_domain(&state, "example.test");
    state
        .node_settings
        .update_remote_access(RemoteAccessSettings {
            enabled: true,
            management_url: DEFAULT_MANAGEMENT_URL.to_string(),
            ..Default::default()
        })
        .unwrap();
    let fake = Arc::new(FakeManagementDns::default());
    set_fake_dns(&state, fake.clone());
    node.set_live(runnable_services(), wt0_addresses());
    let mut record = stored_record("revert-race", Phase::Reverting, DEFAULT_MANAGEMENT_URL);
    record.previous_settings = RemoteAccessSettings::default();
    record.previous_config = MACHINE_CONFIG.to_string();
    state.remote_access.set_pending(Some(record));
    node.block_mode("replace");

    let advance_state = state.clone();
    let advancing = tokio::spawn(async move { advance_pending(&advance_state).await });
    node.wait_patch_started().await;
    let reconcile_state = state.clone();
    let reconciling = tokio::spawn(async move {
        reconcile_remote_services(&reconcile_state, true, Some("100.64.7.9")).await
    });
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    assert_eq!(
        fake.counts().0,
        0,
        "reconcile must wait for the revert rather than publish with enabled=true"
    );
    node.release_patch();
    advancing.await.unwrap();
    reconciling.await.unwrap();
    assert!(!state.node_settings.remote_access().enabled);
    assert!(
        state.remote_access.dns_state().is_none(),
        "reconcile after the revert must see enabled=false"
    );
    assert_eq!(fake.counts().0, 0);
}

#[tokio::test]
async fn status_and_state_file_redact_legacy_provider_config_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("remote-access.json").display().to_string();
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with_sso_path(node, keys, &path, Arc::new(FakeSso::default()));
    state.remote_access.set_dns_state(Some(DnsState {
        fqdn: "nas.example.test".into(),
        target: "100.64.7.9".into(),
        provider: "ovh".into(),
        zone: "example.test".into(),
        record_id: "1".into(),
        owned: true,
        status: "ok".into(),
        error: String::new(),
        updated_at: Some(Utc::now()),
        base_domain: "example.test".into(),
        credentials_secret: "naslos-domain-example-test-creds".into(),
        provider_config: std::collections::HashMap::from([
            ("endpoint".to_string(), "ovh-eu".to_string()),
            (
                "applicationKey".to_string(),
                "legacy-secret-key".to_string(),
            ),
        ]),
        refresh_pending: false,
        pending_cleanup: None,
    }));
    let view = super::status(&state).await.unwrap();
    let json = serde_json::to_string(&view).unwrap();
    assert!(json.contains("ovh-eu"), "{json}");
    assert!(!json.contains("legacy-secret-key"), "{json}");
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(!saved.contains("legacy-secret-key"), "{saved}");
    assert_eq!(
        state
            .remote_access
            .dns_state()
            .unwrap()
            .provider_config
            .get("endpoint")
            .map(String::as_str),
        Some("ovh-eu")
    );
}

#[test]
fn load_persists_sanitized_legacy_dns_provider_config() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("remote-access.json");
    std::fs::write(
        &path,
        r#"{
            "dns": {
                "fqdn": "nas.example.test",
                "target": "100.64.7.9",
                "provider": "ovh",
                "zone": "example.test",
                "recordId": "1",
                "owned": true,
                "status": "ok",
                "baseDomain": "example.test",
                "credentialsSecret": "naslos-domain-example-test-creds",
                "providerConfig": {
                    "endpoint": "ovh-eu",
                    "applicationKey": "legacy-secret-key"
                }
            }
        }"#,
    )
    .unwrap();
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let manager = Manager::new(node, keys, &path.display().to_string());
    let state = manager.dns_state().expect("state loaded");
    assert!(!state.provider_config.contains_key("applicationKey"));
    assert_eq!(
        state.provider_config.get("endpoint").map(String::as_str),
        Some("ovh-eu")
    );
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(!saved.contains("legacy-secret-key"), "{saved}");
    assert!(!saved.contains("applicationKey"), "{saved}");
    assert!(saved.contains("ovh-eu"), "{saved}");
}

#[tokio::test]
async fn secret_write_failure_after_cleanup_restores_secret_and_recreates_record() {
    let dir = tempfile::tempdir().unwrap();
    let (kube, log, secret_file, fail_apply) = install_secret_kubectl(dir.path());
    std::fs::write(&secret_file, OLD_SECRET_FIXTURE).unwrap();
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with_kube(node.clone(), keys, kube);
    state
        .domains
        .upsert(Domain {
            base_domain: "example.test".into(),
            dns_provider: "ovh".into(),
            credentials_secret: "naslos-domain-example-test-creds".into(),
            provider_config: std::collections::HashMap::from([(
                "endpoint".to_string(),
                "ovh-eu".to_string(),
            )]),
            sso: true,
            primary: true,
            ..Default::default()
        })
        .unwrap();
    let fake = Arc::new(FakeManagementDns::default());
    set_fake_dns(&state, fake.clone());
    connect_and_tick(&state, &node).await;
    std::fs::write(&fail_apply, "1").unwrap();
    let rotation = json!({
        "baseDomain": "example.test",
        "dnsProvider": "ovh",
        "fields": {
            "applicationKey": "rotated-key",
            "applicationSecret": "rotated-secret",
            "consumerKey": "rotated-consumer"
        },
        "environment": "staging"
    });
    assert_eq!(
        put_domain(&state, rotation).await,
        axum::http::StatusCode::BAD_REQUEST
    );
    assert_eq!(
        state.domains.get("example.test").unwrap().dns_provider,
        "ovh"
    );
    assert_eq!(fake.counts().2, 1, "old record deleted before secret write");
    let recreated = state.remote_access.dns_state().expect("record recreated");
    assert_eq!(recreated.status, "ok");
    assert_eq!(recreated.target, "100.64.7.9");
    assert_eq!(fake.counts().0, 2);
    // The failed write is followed by a successful restore apply (the failure
    // marker is one-shot); the restored Secret contains the old credentials
    // and no server-managed metadata.
    let bodies = secret_apply_bodies(&log);
    assert!(bodies.len() >= 2, "{bodies:?}");
    assert!(
        bodies
            .first()
            .is_some_and(|body| body.contains("rotated-key")),
        "{bodies:?}"
    );
    let restore = bodies.last().expect("restore apply").clone();
    assert!(restore.contains(OLD_KEY_BASE64), "{restore}");
    assert!(!restore.contains("rotated-key"), "{restore}");
    let saved = std::fs::read_to_string(&secret_file).unwrap();
    assert!(!saved.contains("resourceVersion"), "{saved}");
    assert!(!saved.contains("rotated-key"), "{saved}");
    assert_eq!(
        secret_data_key(&secret_file).as_deref(),
        Some(OLD_KEY_BASE64),
        "the restore apply must succeed and rewrite the Secret"
    );
}

#[tokio::test]
async fn domain_store_upsert_failure_after_cleanup_restores_secret_and_recreates_record() {
    let dir = tempfile::tempdir().unwrap();
    let (kube, log, secret_file, _fail) = install_secret_kubectl(dir.path());
    std::fs::write(&secret_file, OLD_SECRET_FIXTURE).unwrap();
    let domain_dir = dir.path().join("domains");
    std::fs::create_dir(&domain_dir).unwrap();
    let domains_path = domain_dir.join("domains.json").display().to_string();
    let domains = Arc::new(crate::certs::Store::new(&domains_path));
    domains.load().unwrap();
    domains
        .upsert(Domain {
            base_domain: "example.test".into(),
            dns_provider: "ovh".into(),
            credentials_secret: "naslos-domain-example-test-creds".into(),
            provider_config: std::collections::HashMap::from([(
                "endpoint".to_string(),
                "ovh-eu".to_string(),
            )]),
            sso: true,
            primary: true,
            ..Default::default()
        })
        .unwrap();
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with_domains_store(node.clone(), keys, Some(kube), domains);
    let fake = Arc::new(FakeManagementDns::default());
    set_fake_dns(&state, fake.clone());
    connect_and_tick(&state, &node).await;
    std::fs::remove_file(&domains_path).unwrap();
    std::fs::create_dir(&domains_path).unwrap();
    let rotation = json!({
        "baseDomain": "example.test",
        "dnsProvider": "ovh",
        "fields": {
            "applicationKey": "rotated-key",
            "applicationSecret": "rotated-secret",
            "consumerKey": "rotated-consumer"
        },
        "environment": "staging"
    });
    let status = put_domain(&state, rotation).await;
    assert_eq!(status, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
    let domain = state.domains.get("example.test").unwrap();
    assert_eq!(
        domain.provider_config.get("endpoint").map(String::as_str),
        Some("ovh-eu")
    );
    let recreated = state.remote_access.dns_state().expect("record recreated");
    assert_eq!(recreated.status, "ok");
    assert_eq!(recreated.target, "100.64.7.9");
    assert_eq!(fake.counts().0, 2);
    // A successful credential write is rolled back with a snapshot that
    // strips server-managed metadata so the restore apply does not conflict
    // with the write it is undoing.
    let bodies = secret_apply_bodies(&log);
    assert!(bodies.len() >= 2, "{bodies:?}");
    assert!(
        bodies
            .first()
            .is_some_and(|body| body.contains("rotated-key")),
        "{bodies:?}"
    );
    let restore = bodies.last().expect("restore apply").clone();
    assert!(restore.contains(OLD_KEY_BASE64), "{restore}");
    for server_managed in [
        "resourceVersion",
        "uid",
        "creationTimestamp",
        "managedFields",
    ] {
        assert!(
            !restore.contains(&format!("\"{server_managed}\"")),
            "restored Secret still carries {server_managed}: {restore}"
        );
    }
    assert!(
        restore.contains("\"labels\":{\"app\":\"naslos\"}"),
        "{restore}"
    );
    assert!(
        restore.contains("\"annotations\":{\"naslos.io/keep\":\"yes\"}"),
        "{restore}"
    );
    assert_eq!(
        secret_data_key(&secret_file).as_deref(),
        Some(OLD_KEY_BASE64)
    );
}

#[tokio::test]
async fn config_import_upsert_failure_after_cleanup_reconciles_the_old_record() {
    let dir = tempfile::tempdir().unwrap();
    let domain_dir = dir.path().join("domains");
    std::fs::create_dir(&domain_dir).unwrap();
    let domains_path = domain_dir.join("domains.json").display().to_string();
    let domains = Arc::new(crate::certs::Store::new(&domains_path));
    domains.load().unwrap();
    domains
        .upsert(Domain {
            base_domain: "example.test".into(),
            dns_provider: "ovh".into(),
            credentials_secret: "naslos-domain-example-test-creds".into(),
            provider_config: std::collections::HashMap::from([(
                "endpoint".to_string(),
                "ovh-eu".to_string(),
            )]),
            sso: true,
            primary: false,
            ..Default::default()
        })
        .unwrap();
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let state = state_with_domains_store(node.clone(), keys, None, domains);
    let fake = Arc::new(FakeManagementDns::default());
    set_fake_dns(&state, fake.clone());
    connect_and_tick(&state, &node).await;
    std::fs::remove_file(&domains_path).unwrap();
    std::fs::create_dir(&domains_path).unwrap();
    let doc = json!({
        "kind": "naslos-config-export",
        "schemaVersion": 1,
        "generatedAt": "2026-11-22T00:00:00Z",
        "naslosVersion": "0.6.0",
        "baseDomain": "",
        "shares": [],
        "storageSchedules": [],
        "buddySchedules": [],
        "domains": [{
            "baseDomain": "example.test",
            "dnsProvider": "cloudflare",
            "providerConfig": { "proxied": "false" },
            "acmeEmail": "ops@example.test",
            "environment": "staging",
            "primary": false,
            "sso": true,
            "appRecordsDdnsEntry": null
        }],
        "ddnsEntries": [],
        "apps": [],
        "datasetRegistry": []
    });
    let query = crate::server::config_import::ImportQuery {
        apply: Some("true".into()),
        confirm: "apply".into(),
    };
    let _ = crate::server::config_import::import_bytes(&state, &query, doc.to_string().as_bytes())
        .await;
    assert_eq!(
        state.domains.get("example.test").unwrap().dns_provider,
        "ovh"
    );
    let recovered = state
        .remote_access
        .dns_state()
        .expect("old record recreated");
    assert_eq!(recovered.status, "ok");
    assert_eq!(recovered.provider, "ovh");
    assert_eq!(fake.counts().0, 2);
    assert_eq!(fake.counts().2, 1);
}

#[tokio::test]
async fn raw_sso_pending_cleanup_survives_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("remote-access.json").display().to_string();
    let node = FakeNode::new(MACHINE_CONFIG);
    let keys = FakeKeys::new();
    let sso = Arc::new(FakeSso::default());
    let state = state_with_sso_path(node.clone(), keys.clone(), &path, sso.clone());
    add_dns_domain(&state, "example.test");
    connect_and_tick(&state, &node).await;
    assert_eq!(sso.last().unwrap().1, vec!["100.64.7.9".to_string()]);

    // Restart: persisted applied raw host exists, node now disconnected.
    let node2 = FakeNode::new(MACHINE_CONFIG);
    let sso2 = Arc::new(FakeSso::default());
    let restarted = state_with_sso_path(node2, keys, &path, sso2.clone());
    add_dns_domain(&restarted, "example.test");
    crate::remote_access::reconcile_remote_services(&restarted, false, None).await;
    assert_eq!(
        sso2.attempts(),
        1,
        "startup reconcile syncs the pending cleanup"
    );
    assert!(
        sso2.last().unwrap().1.is_empty(),
        "stale exact-IP host removed"
    );
    assert_eq!(restarted.remote_access.raw_sso_host(), None);
}

#[tokio::test]
async fn private_app_records_are_cleaned_before_a_credential_rotation_overwrites_the_secret() {
    use crate::apps::{AppDns, DnsState, Exposure, ExposureLevel, Record};
    use std::sync::Arc;

    struct SelectiveRouter;

    #[async_trait::async_trait]
    impl crate::apps::Router for SelectiveRouter {
        async fn apply(
            &self,
            rec: &Record,
            _namespace: &str,
            _base_domain: &str,
            _sso_domains: &[String],
        ) -> Result<(), String> {
            if rec.name == "invalid-private" {
                return Err("managed domain is not an SSO domain".to_string());
            }
            Ok(())
        }
        async fn delete(&self, _namespace: &str, _name: &str) -> Result<(), String> {
            Ok(())
        }
    }

    struct RecordingDns {
        secret_file: std::path::PathBuf,
        seen: Arc<StdMutex<String>>,
        calls: Arc<AtomicUsize>,
        reconciles: Arc<AtomicUsize>,
        reconcile_secret: Arc<StdMutex<String>>,
        reconciled_names: Arc<StdMutex<Vec<String>>>,
        fail: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl AppDns for RecordingDns {
        async fn reconcile(&self, rec: &Record, _base_domain: &str) -> Option<DnsState> {
            self.reconciles.fetch_add(1, Ordering::SeqCst);
            self.reconciled_names.lock().unwrap().push(rec.name.clone());
            *self.reconcile_secret.lock().unwrap() =
                std::fs::read_to_string(&self.secret_file).unwrap_or_default();
            if rec.dns.is_some() || rec.exposure.effective_level() != ExposureLevel::Private {
                return rec.dns.clone();
            }
            Some(DnsState {
                fqdn: format!("{}.example.test", rec.exposure.subdomain),
                target: "100.64.7.9".into(),
                provider: "ovh".into(),
                zone: "example.test".into(),
                record_id: "recreated".into(),
                owned: true,
                status: "ok".into(),
                base_domain: "example.test".into(),
                credentials_secret: "naslos-domain-example-test-creds".into(),
                ..DnsState::default()
            })
        }
        async fn remove(&self, _rec: &Record) -> Result<(), String> {
            Ok(())
        }
        async fn remove_domain(
            &self,
            rec: &Record,
            base_domain: &str,
            _app_base_domain: &str,
        ) -> (Option<DnsState>, Option<String>) {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail.load(Ordering::SeqCst) {
                return (
                    rec.dns.clone(),
                    Some(format!("simulated cleanup failure for {base_domain}")),
                );
            }
            let current = std::fs::read_to_string(&self.secret_file).unwrap_or_default();
            *self.seen.lock().unwrap() = current;
            (None, None)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let (kube, _log, secret_file, fail_apply) = install_secret_kubectl(dir.path());
    std::fs::write(&secret_file, OLD_SECRET_FIXTURE).unwrap();
    let initial_secret = std::fs::read_to_string(&secret_file).unwrap();
    let seen = Arc::new(StdMutex::new(String::new()));
    let calls = Arc::new(AtomicUsize::new(0));
    let reconciles = Arc::new(AtomicUsize::new(0));
    let reconcile_secret = Arc::new(StdMutex::new(String::new()));
    let reconciled_names = Arc::new(StdMutex::new(Vec::new()));
    let fail = Arc::new(AtomicBool::new(true));
    let dns = Arc::new(RecordingDns {
        secret_file: secret_file.clone(),
        seen: seen.clone(),
        calls: calls.clone(),
        reconciles: reconciles.clone(),
        reconcile_secret: reconcile_secret.clone(),
        reconciled_names: reconciled_names.clone(),
        fail: fail.clone(),
    });
    let record = Record {
        name: "jellyfin".into(),
        base_domain: "apps.example.test".into(),
        exposure: Exposure {
            subdomain: "jellyfin".into(),
            tls: true,
            auth: true,
            level: ExposureLevel::Private,
            ..Exposure::default()
        },
        dns: Some(DnsState {
            fqdn: "jellyfin.example.test".into(),
            target: "100.64.7.9".into(),
            provider: "ovh".into(),
            zone: "example.test".into(),
            record_id: "a1".into(),
            owned: true,
            status: "ok".into(),
            base_domain: "example.test".into(),
            credentials_secret: "naslos-domain-example-test-creds".into(),
            ..DnsState::default()
        }),
        ..Record::default()
    };
    let conflict_private = Record {
        name: "conflict-private".into(),
        base_domain: "apps.example.test".into(),
        exposure: Exposure {
            subdomain: "conflict".into(),
            tls: true,
            auth: true,
            level: ExposureLevel::Private,
            ..Exposure::default()
        },
        ..Record::default()
    };
    let conflict_public = Record {
        name: "conflict-public".into(),
        base_domain: "example.test".into(),
        exposure: Exposure {
            subdomain: "conflict".into(),
            tls: true,
            auth: true,
            level: ExposureLevel::Public,
            ..Exposure::default()
        },
        ..Record::default()
    };
    let invalid_private = Record {
        name: "invalid-private".into(),
        base_domain: "apps.example.test".into(),
        exposure: Exposure {
            subdomain: "invalid".into(),
            tls: true,
            auth: true,
            level: ExposureLevel::Private,
            ..Exposure::default()
        },
        ..Record::default()
    };
    let app_store = dir.path().join("apps.json");
    let mgr = Arc::new(crate::apps::test_manager_with_dns(
        &app_store.display().to_string(),
        vec![record, conflict_private, conflict_public, invalid_private],
        Some(Arc::new(SelectiveRouter) as Arc<dyn crate::apps::Router>),
        None,
        Some(dns.clone() as Arc<dyn AppDns>),
    ));
    *mgr.remote_exposure_handle().write().unwrap() = crate::apps::RemoteExposure {
        known: true,
        connected: true,
        netbird_ip: Some("100.64.7.9".into()),
        managed_domain: Some("example.test".into()),
    };

    let mut state = AppState::for_test("test-secret");
    state.node_settings = Arc::new(SettingsStore::new(""));
    state.remote_access = Manager::new(FakeNode::new(MACHINE_CONFIG), FakeKeys::new(), "");
    state.kube = Some(kube);
    state.app_manager = Some(mgr.clone());
    state
        .domains
        .upsert(Domain {
            base_domain: "example.test".into(),
            dns_provider: "ovh".into(),
            credentials_secret: "naslos-domain-example-test-creds".into(),
            provider_config: std::collections::HashMap::from([(
                "endpoint".to_string(),
                "ovh-eu".to_string(),
            )]),
            sso: true,
            primary: true,
            ..Default::default()
        })
        .unwrap();
    let state = Arc::new(state);
    let rotation = json!({
        "baseDomain": "example.test",
        "dnsProvider": "ovh",
        "fields": {
            "applicationKey": "rotated-key",
            "applicationSecret": "rotated-secret",
            "consumerKey": "rotated-consumer"
        },
        "environment": "staging"
    });

    // Failure removing the owned Private record aborts with 502 before the
    // new credentials are written or the domain is changed.
    assert_eq!(
        put_domain(&state, rotation.clone()).await,
        axum::http::StatusCode::BAD_GATEWAY
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        std::fs::read_to_string(&secret_file).unwrap(),
        initial_secret,
        "secret must not be overwritten when Private cleanup failed"
    );
    assert_eq!(
        state.domains.get("example.test").unwrap().dns_provider,
        "ovh"
    );

    // An abort AFTER a successful cleanup (credential write failure) restores
    // the old Secret and re-creates the owned Private A record with the old
    // credentials.
    fail.store(false, Ordering::SeqCst);
    std::fs::write(&fail_apply, "1").unwrap();
    assert_eq!(
        put_domain(&state, rotation.clone()).await,
        axum::http::StatusCode::BAD_REQUEST
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let after_abort = std::fs::read_to_string(&secret_file).unwrap();
    assert!(after_abort.contains(OLD_KEY_BASE64), "{after_abort}");
    assert!(!after_abort.contains("rotated-key"), "{after_abort}");
    assert_eq!(
        secret_data_key(&secret_file).as_deref(),
        Some(OLD_KEY_BASE64)
    );
    assert_ne!(
        reconcile_secret.lock().unwrap().as_str(),
        "",
        "rollback must reconcile the cleared app record"
    );
    assert!(
        reconcile_secret.lock().unwrap().contains(OLD_KEY_BASE64),
        "rollback reconciliation uses the restored (old) credentials: {}",
        reconcile_secret.lock().unwrap()
    );
    assert!(
        !reconcile_secret.lock().unwrap().contains("rotated"),
        "rollback must not see rotated credentials"
    );
    let restored = mgr
        .view("jellyfin")
        .await
        .unwrap()
        .record
        .dns
        .expect("Private A record state restored after abort");
    assert!(restored.owned);
    assert_eq!(restored.fqdn, "jellyfin.example.test");
    assert_eq!(restored.record_id, "recreated");
    let conflict_rec = mgr.view("conflict-private").await.unwrap().record;
    assert!(
        conflict_rec.dns.is_none(),
        "a conflicting Private app stays withheld after abort restore"
    );
    assert!(conflict_rec.last_error.contains("conflict.example.test"));
    let invalid_rec = mgr.view("invalid-private").await.unwrap().record;
    assert!(
        invalid_rec.dns.is_none(),
        "a validation-failing Private app stays withheld after abort restore"
    );
    assert!(!invalid_rec.last_error.is_empty());
    {
        let names = reconciled_names.lock().unwrap();
        assert!(!names.contains(&"conflict-private".to_string()));
        assert!(!names.contains(&"invalid-private".to_string()));
    }

    // Success: cleanup sees the OLD Secret (before apply writes the rotated
    // one), the Secret rotates, and reconcile_dns_for_domain re-creates the
    // Private A record with the rotated credentials even though the app base
    // domain differs from the managed domain.
    let reconciles_before = reconciles.load(Ordering::SeqCst);
    assert_eq!(
        put_domain(&state, rotation).await,
        axum::http::StatusCode::OK
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert!(
        seen.lock().unwrap().contains(OLD_KEY_BASE64),
        "Private cleanup must see the old credentials: {}",
        seen.lock().unwrap()
    );
    assert!(
        !seen.lock().unwrap().contains("rotated"),
        "Private cleanup must run before the rotated credentials are written"
    );
    assert_ne!(
        std::fs::read_to_string(&secret_file).unwrap(),
        initial_secret
    );
    assert!(
        reconciles.load(Ordering::SeqCst) > reconciles_before,
        "the Private record must be re-created after the rotation"
    );
    assert!(
        !reconcile_secret.lock().unwrap().contains(OLD_KEY_BASE64),
        "re-creation runs after the rotated Secret is written: {}",
        reconcile_secret.lock().unwrap()
    );
    let recreated = mgr
        .view("jellyfin")
        .await
        .unwrap()
        .record
        .dns
        .expect("Private A record state re-created after rotation");
    assert!(recreated.owned);
    assert_eq!(recreated.record_id, "recreated");
    assert_eq!(
        recreated.credentials_secret,
        "naslos-domain-example-test-creds"
    );
    let conflict_rec = mgr.view("conflict-private").await.unwrap().record;
    assert!(
        conflict_rec.dns.is_none(),
        "a conflicting Private app is not republished on rotation"
    );
    assert!(conflict_rec.last_error.contains("conflict.example.test"));
    let invalid_rec = mgr.view("invalid-private").await.unwrap().record;
    assert!(
        invalid_rec.dns.is_none(),
        "a validation-failing Private app is not republished on rotation"
    );
    assert!(!invalid_rec.last_error.is_empty());
    let names = reconciled_names.lock().unwrap();
    assert!(!names.contains(&"conflict-private".to_string()));
    assert!(!names.contains(&"invalid-private".to_string()));
}
