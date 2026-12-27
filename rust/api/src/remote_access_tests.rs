use super::*;
use crate::certs::Domain;
use crate::node_settings::{RemoteAccessSettings, Store as SettingsStore};
use crate::state::AppState;
use std::sync::atomic::{AtomicBool, Ordering};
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
    fail_mode: StdMutex<Option<String>>,
    fail_text: StdMutex<String>,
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
            fail_mode: StdMutex::new(None),
            fail_text: StdMutex::new("simulated patch failure".to_string()),
        })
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
        let mode_fails = self
            .fail_mode
            .lock()
            .unwrap()
            .as_deref()
            .is_some_and(|m| m == mode);
        if self.fail_any.load(Ordering::SeqCst) || mode_fails {
            return Err(self.fail_text.lock().unwrap().clone());
        }
        Ok(())
    }
    async fn replace(&self, config: &str, mode: &str) -> Result<(), String> {
        self.replaced
            .lock()
            .unwrap()
            .push((config.to_string(), mode.to_string()));
        self.state.lock().unwrap().config = config.to_string();
        Ok(())
    }
    async fn addresses(&self) -> Result<Vec<Value>, String> {
        Ok(self.state.lock().unwrap().addresses.clone())
    }
    async fn services(&self) -> Result<Vec<Value>, String> {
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
}

impl FakeKeys {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    fn key(&self) -> Option<String> {
        self.key.lock().unwrap().clone()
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

fn state_with(node: Arc<FakeNode>, keys: Arc<FakeKeys>) -> Arc<AppState> {
    state_with_path(node, keys, "")
}

fn state_with_path(node: Arc<FakeNode>, keys: Arc<FakeKeys>, path: &str) -> Arc<AppState> {
    let mut state = AppState::for_test("test-secret");
    state.node_settings = Arc::new(SettingsStore::new(""));
    state.remote_access = Manager::new(node, keys, path);
    Arc::new(state)
}

fn add_managed_domain(state: &AppState, base: &str) {
    state
        .domains
        .upsert(Domain {
            base_domain: base.to_string(),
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
    assert_eq!(
        validate_management_url("https://api.netbird.io:443", false)
            .await
            .unwrap(),
        DEFAULT_MANAGEMENT_URL
    );
    assert_eq!(
        validate_management_url("https://api.netbird.io", false)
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
