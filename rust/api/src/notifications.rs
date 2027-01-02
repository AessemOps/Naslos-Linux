//! ntfy push notifications (port of `api/internal/notifications`).

use std::sync::Mutex;
use std::time::Duration;

/// The type of event that triggers a notification.
pub type EventType = String;
pub const EVENT_ZFS_HEALTH: &str = "zfs_health";
pub const EVENT_DISK_FAILURE: &str = "disk_failure";
pub const EVENT_BACKUP_FAILURE: &str = "backup_failure";
pub const EVENT_BACKUP_SUCCESS: &str = "backup_success";
pub const EVENT_AUDIT: &str = "audit";
/// A pool crossed a capacity threshold (FR-ALT-10). Severity follows the
/// threshold: warning, error or critical.
pub const EVENT_CAPACITY: &str = "capacity";
/// A dataset quota (or refquota) is near full (FR-ALT-11).
pub const EVENT_QUOTA: &str = "quota";
/// A finished scrub reported one or more errors (FR-ALT-12).
pub const EVENT_SCRUB_ERROR: &str = "scrub_error";
/// A local replication or app-lifecycle job failed (FR-ALT-13). Buddy and
/// cloud backup jobs already emit `backup_failure`.
pub const EVENT_JOB_FAILURE: &str = "job_failure";
/// A scheduled SMART self-test (short or long) failed (FR-DHK-07).
pub const EVENT_SMART_SELFTEST_FAILED: &str = "smart_selftest_failed";
/// The UPS switched to battery power (FR-UPS-03).
pub const EVENT_UPS_ON_BATTERY: &str = "ups_on_battery";
/// The UPS reports a low battery (FR-UPS-03).
pub const EVENT_UPS_LOW_BATTERY: &str = "ups_low_battery";
/// The configured shutdown policy fired and the node is powering off
/// (FR-UPS-04).
pub const EVENT_UPS_SHUTDOWN: &str = "ups_shutdown";
/// The NUT server stopped answering during an outage (FR-UPS-03).
pub const EVENT_UPS_COMMS_LOST: &str = "ups_comms_lost";
/// Utility power returned and a shutdown sequence was cancelled (FR-UPS-04).
pub const EVENT_UPS_POWER_RESTORED: &str = "ups_power_restored";
/// The Talos power-off failed; the API retries with backoff (FR-UPS-04).
pub const EVENT_UPS_SHUTDOWN_FAILED: &str = "ups_shutdown_failed";
/// NetBird remote access went down while enabled (FR-NB-08).
pub const EVENT_REMOTE_ACCESS_LOST: &str = "remote_access_lost";
/// NetBird remote access came back while enabled (FR-NB-08).
pub const EVENT_REMOTE_ACCESS_RESTORED: &str = "remote_access_restored";
/// NetBird guarded-apply cleanup exhausted its retry budget (FR-NB-04/08).
pub const EVENT_REMOTE_ACCESS_CLEANUP_FAILED: &str = "remote_access_cleanup_failed";
/// A managed TLS certificate is expired or nearing expiration.
pub const EVENT_CERT_EXPIRING: &str = "cert_expiring";
/// A managed TLS certificate failed ACME issuance or renewal.
pub const EVENT_CERT_RENEWAL_FAILED: &str = "cert_renewal_failed";
/// The event name used by a channel's manual test action. It is not routable.
pub const EVENT_TEST: &str = "test";

/// The current notification-settings schema version. A bump runs the load-time
/// event migration (see [`INTRODUCED_EVENTS`]).
pub const SETTINGS_VERSION: u32 = 1;

/// An event id introduced after channels were first persisted. An upgraded
/// install loads its saved `enabledEvents` verbatim and matches events exactly,
/// so a new default-on event would never fire until an operator noticed and
/// subscribed. The load-time migration appends each introduced event once and
/// records that it was offered, so a later opt-out sticks forever.
pub struct IntroducedEvent {
    pub id: &'static str,
    /// The release that introduced the event, for the record only.
    pub release: &'static str,
}

/// Every event id added since channels were first persisted. Add one entry when
/// a new default-on event ships.
pub const INTRODUCED_EVENTS: &[IntroducedEvent] = &[
    // The SMART self-test event (#339) and all six UPS events are new in this
    // release; an upgraded install must gain every one.
    IntroducedEvent {
        id: EVENT_SMART_SELFTEST_FAILED,
        release: "0.7.87",
    },
    // All six UPS events are new in 0.7.87; a 0.7.80 install must gain every
    // one, not just the two the first draft listed, or the on-battery,
    // low-battery, shutdown and comms-lost alerts would never fire.
    IntroducedEvent {
        id: EVENT_UPS_ON_BATTERY,
        release: "0.7.87",
    },
    IntroducedEvent {
        id: EVENT_UPS_LOW_BATTERY,
        release: "0.7.87",
    },
    IntroducedEvent {
        id: EVENT_UPS_SHUTDOWN,
        release: "0.7.87",
    },
    IntroducedEvent {
        id: EVENT_UPS_COMMS_LOST,
        release: "0.7.87",
    },
    IntroducedEvent {
        id: EVENT_UPS_POWER_RESTORED,
        release: "0.7.87",
    },
    IntroducedEvent {
        id: EVENT_UPS_SHUTDOWN_FAILED,
        release: "0.7.87",
    },
    // The disaster-recovery scheduled config-backup failure (FR-CFG-08).
    IntroducedEvent {
        id: EVENT_BACKUP_FAILURE,
        release: "0.7.87",
    },
    // NetBird remote access lost/restored (FR-NB-08), introduced in 1.0.
    IntroducedEvent {
        id: EVENT_REMOTE_ACCESS_LOST,
        release: "1.0.0",
    },
    IntroducedEvent {
        id: EVENT_REMOTE_ACCESS_RESTORED,
        release: "1.0.0",
    },
    IntroducedEvent {
        id: EVENT_REMOTE_ACCESS_CLEANUP_FAILED,
        release: "1.0.0",
    },
    IntroducedEvent {
        id: EVENT_CERT_EXPIRING,
        release: "1.0.0",
    },
    IntroducedEvent {
        id: EVENT_CERT_RENEWAL_FAILED,
        release: "1.0.0",
    },
];

/// The ids every freshly-defaulted channel starts with.
pub fn default_offered_events() -> Vec<String> {
    INTRODUCED_EVENTS
        .iter()
        .map(|event| event.id.to_string())
        .collect()
}

/// Append newly-introduced events to a persisted channel exactly once.
///
/// `applied` is the recorded set of introduced ids already offered; an id in it
/// is never re-added (an operator's opt-out sticks). Returns whether anything
/// changed, so the caller can persist the migrated document.
pub fn migrate_event_defaults(enabled: &mut Vec<String>, applied: &mut Vec<String>) -> bool {
    let mut changed = false;
    for event in INTRODUCED_EVENTS {
        if applied.iter().any(|id| id == event.id) {
            continue;
        }
        if !enabled.iter().any(|id| id == event.id) {
            enabled.push(event.id.to_string());
        }
        applied.push(event.id.to_string());
        changed = true;
    }
    changed
}

/// The notification severity level.
pub type Severity = String;
pub const SEVERITY_INFO: &str = "info";
pub const SEVERITY_WARNING: &str = "warning";
pub const SEVERITY_ERROR: &str = "error";
pub const SEVERITY_CRITICAL: &str = "critical";

/// The ntfy notification configuration.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Settings {
    pub enabled: bool,
    #[serde(rename = "serverUrl", default)]
    pub server_url: String,
    #[serde(default)]
    pub topic: String,
    #[serde(rename = "authToken", default)]
    pub auth_token: String,
    #[serde(default)]
    pub email: String,
    #[serde(rename = "enabledEvents", default)]
    pub enabled_events: Vec<EventType>,
    #[serde(rename = "minSeverity", default)]
    pub min_severity: Severity,
    /// Explicit acknowledgement that a plaintext `http` server URL is
    /// acceptable even though the bearer token would travel unencrypted.
    #[serde(rename = "allowInsecureHttp", default)]
    pub allow_insecure_http: bool,
    /// Notification-settings schema version (see [`SETTINGS_VERSION`]).
    #[serde(default)]
    pub version: u32,
    /// Introduced event ids already offered to this channel. A later opt-out is
    /// permanent because the id stays recorded here.
    #[serde(rename = "eventDefaultsApplied", default)]
    pub event_defaults_applied: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            server_url: "https://ntfy.sh".to_string(),
            topic: "naslos-alerts".to_string(),
            auth_token: String::new(),
            email: String::new(),
            enabled_events: vec![
                EVENT_ZFS_HEALTH.to_string(),
                EVENT_DISK_FAILURE.to_string(),
                EVENT_CAPACITY.to_string(),
                EVENT_QUOTA.to_string(),
                EVENT_SCRUB_ERROR.to_string(),
                EVENT_JOB_FAILURE.to_string(),
                EVENT_SMART_SELFTEST_FAILED.to_string(),
                EVENT_UPS_ON_BATTERY.to_string(),
                EVENT_UPS_LOW_BATTERY.to_string(),
                EVENT_UPS_SHUTDOWN.to_string(),
                EVENT_UPS_COMMS_LOST.to_string(),
                EVENT_UPS_POWER_RESTORED.to_string(),
                EVENT_UPS_SHUTDOWN_FAILED.to_string(),
                EVENT_BACKUP_FAILURE.to_string(),
                EVENT_REMOTE_ACCESS_LOST.to_string(),
                EVENT_REMOTE_ACCESS_RESTORED.to_string(),
                EVENT_REMOTE_ACCESS_CLEANUP_FAILED.to_string(),
                EVENT_CERT_EXPIRING.to_string(),
                EVENT_CERT_RENEWAL_FAILED.to_string(),
            ],
            min_severity: SEVERITY_WARNING.to_string(),
            allow_insecure_http: false,
            version: SETTINGS_VERSION,
            event_defaults_applied: default_offered_events(),
        }
    }
}

/// A notification to be sent.
#[derive(Debug, Clone, Default)]
pub struct Notification {
    pub title: String,
    pub message: String,
    pub severity: Severity,
    pub tags: Vec<String>,
}

/// Manages ntfy notifications.
pub struct Manager {
    settings: Mutex<Settings>,
    client: reqwest::Client,
    config_path: String,
}

impl Manager {
    pub fn new(config_path: &str) -> Self {
        let mut m = Self {
            settings: Mutex::new(Settings::default()),
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap_or_default(),
            config_path: config_path.to_string(),
        };
        m.load();
        m
    }

    pub fn from_env() -> Self {
        Self::new(
            &std::env::var("NOTIFICATIONS_CONFIG")
                .unwrap_or_else(|_| "/var/lib/naslos/notifications.json".to_string()),
        )
    }

    fn load(&mut self) {
        if self.config_path.is_empty() {
            return;
        }
        let Ok(data) = std::fs::read(&self.config_path) else {
            return;
        };
        if let Ok(mut settings) = serde_json::from_slice::<Settings>(&data) {
            // A pre-migration document has no `version` (0). Offer newly-added
            // default events once and persist so the record sticks.
            let changed = migrate_event_defaults(
                &mut settings.enabled_events,
                &mut settings.event_defaults_applied,
            ) || settings.version != SETTINGS_VERSION;
            settings.version = SETTINGS_VERSION;
            if changed {
                if let Err(e) = self.save(&settings) {
                    tracing::warn!("could not persist the migrated notification events: {e}");
                }
            }
            *self.settings.lock().unwrap() = settings;
        }
    }

    fn save(&self, settings: &Settings) -> Result<(), String> {
        if self.config_path.is_empty() {
            return Ok(());
        }
        let data =
            serde_json::to_vec_pretty(settings).map_err(|e| format!("marshaling settings: {e}"))?;
        // 0600: this file holds the ntfy auth token.
        crate::chartsrepo::write_atomic(&self.config_path, &data, 0o600, 0o750)
    }

    pub fn get_settings(&self) -> Settings {
        self.settings.lock().unwrap().clone()
    }

    /// Update settings. `auth_token` is a pointer: `None` keeps the existing
    /// token, `Some("")` clears it, `Some(v)` replaces it.
    pub fn update_settings(
        &self,
        mut settings: Settings,
        auth_token: Option<&str>,
    ) -> Result<(), String> {
        let existing = self.settings.lock().unwrap().auth_token.clone();
        settings.auth_token = match auth_token {
            Some(v) => v.to_string(),
            None => existing,
        };
        settings.server_url = settings.server_url.trim().to_string();
        settings.topic = settings.topic.trim().to_string();
        // Server-owned migration state: never taken from a request body.
        settings.version = SETTINGS_VERSION;
        settings.event_defaults_applied =
            self.settings.lock().unwrap().event_defaults_applied.clone();
        if settings.min_severity.trim().is_empty() {
            settings.min_severity = SEVERITY_WARNING.to_string();
        }
        validate_settings(&settings)?;
        // Persist first: a failed write must not leave the in-memory settings
        // mutated (and apparently saved).
        self.save(&settings)?;
        *self.settings.lock().unwrap() = settings;
        Ok(())
    }

    /// Whether an event type is one the operator subscribes to.
    pub fn event_enabled(&self, event: &str) -> bool {
        self.settings
            .lock()
            .unwrap()
            .enabled_events
            .iter()
            .any(|e| e == event)
    }

    /// Send a notification via ntfy. A notification dropped by the channel's
    /// enabled flag or severity floor is `Ok(())`, like the other channels.
    pub async fn send(&self, notif: &Notification) -> Result<(), String> {
        let settings = self.get_settings();
        if !settings.enabled {
            return Ok(());
        }
        if !severity_meets_threshold(&notif.severity, &settings.min_severity) {
            return Ok(());
        }
        self.publish(&settings, notif).await
    }

    /// Send a test notification. Requires the channel to be enabled but
    /// bypasses the severity floor, so the transport can be verified before
    /// events are routed to it.
    pub async fn send_test(&self) -> Result<(), String> {
        let settings = self.get_settings();
        if !settings.enabled {
            return Err("ntfy channel is disabled".to_string());
        }
        self.publish(
            &settings,
            &Notification {
                title: "Naslos Test".to_string(),
                message: "This is a test notification from Naslos.".to_string(),
                severity: SEVERITY_INFO.to_string(),
                tags: vec!["white_check_mark".to_string(), "naslos".to_string()],
            },
        )
        .await
    }

    /// Deliver one notification to the configured topic, without routing or
    /// severity filtering.
    async fn publish(&self, settings: &Settings, notif: &Notification) -> Result<(), String> {
        validate_settings(settings)?;
        let target = notification_url(&settings.server_url, &settings.topic)?;
        // Resolve once more at send time and pin the connection to the vetted
        // address, so the host cannot be rebound between validation and the
        // request (AUD-2611-T7-1).
        let client = self.pinned_client(&target, settings).await?;

        let mut rb = client
            .post(&target)
            .header("Title", &notif.title)
            .header("X-Priority", severity_to_priority(&notif.severity))
            .body(notif.message.clone());
        if !notif.tags.is_empty() {
            rb = rb.header("Tags", notif.tags.join(","));
        }
        if !settings.auth_token.is_empty() {
            rb = rb.bearer_auth(&settings.auth_token);
        }
        if !settings.email.is_empty() {
            rb = rb.header("X-Email", &settings.email);
        }
        let resp = rb.send().await.map_err(|e| transport_error(&e))?;
        check_status(resp.status())
    }

    /// A client pinned to the checked address of `target`; a literal address
    /// uses the shared client (it cannot be rebound).
    async fn pinned_client(
        &self,
        target: &str,
        settings: &Settings,
    ) -> Result<reqwest::Client, String> {
        let parsed = reqwest::Url::parse(target).map_err(|_| "invalid ntfy target".to_string())?;
        require_secure_transport(&parsed, settings)?;
        let host = parsed
            .host_str()
            .ok_or("ntfy target has no host".to_string())?;
        let port = parsed.port_or_known_default().unwrap_or(443);
        if host.parse::<std::net::IpAddr>().is_ok() {
            return Ok(self.client.clone());
        }
        let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host, port))
            .await
            .map_err(|_| "cannot resolve the ntfy host".to_string())?
            .collect();
        let Some(pinned) = addrs.first().copied() else {
            return Err("the ntfy host did not resolve".to_string());
        };
        if addrs
            .iter()
            .any(|addr| crate::ddns::drivers::blocked_ip(&addr.ip()))
        {
            return Err("refusing to send notifications to a non-public address".to_string());
        }
        reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .resolve(host, pinned)
            .build()
            .map_err(|e| format!("building the ntfy client: {e}"))
    }
}

/// Validate settings at save time. A disabled channel may keep an empty
/// destination; an enabled one needs a non-empty server URL and topic.
pub fn validate_settings(settings: &Settings) -> Result<(), String> {
    if !settings.min_severity.trim().is_empty() && !valid_severity(settings.min_severity.trim()) {
        return Err(format!(
            "unknown minimum severity {:?}",
            settings.min_severity
        ));
    }
    let server_url = settings.server_url.trim();
    if settings.enabled && server_url.is_empty() {
        return Err("ntfy server URL is required when the channel is enabled".to_string());
    }
    if !server_url.is_empty() {
        let parsed = parse_server_url(server_url)?;
        require_secure_transport(&parsed, settings)?;
    }
    let topic = settings.topic.trim();
    if settings.enabled && topic.is_empty() {
        return Err("ntfy topic is required when the channel is enabled".to_string());
    }
    if !topic.is_empty() && !valid_topic(topic) {
        return Err("ntfy topic may only contain letters, digits, '-' and '_'".to_string());
    }
    Ok(())
}

/// Parse and syntax-check an ntfy server URL (no network resolution here; the
/// send path resolves with `tokio::net::lookup_host`).
fn parse_server_url(server_url: &str) -> Result<reqwest::Url, String> {
    let parsed =
        reqwest::Url::parse(server_url).map_err(|_| "invalid ntfy server URL".to_string())?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(format!(
            "ntfy server URL must use http or https, got {:?}",
            parsed.scheme()
        ));
    }
    let host = parsed
        .host_str()
        .ok_or("ntfy server URL has no host")?
        .trim_start_matches('[')
        .trim_end_matches(']');
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        if crate::ddns::drivers::blocked_ip(&ip) {
            return Err("refusing to target a non-public address".to_string());
        }
    }
    Ok(parsed)
}

/// Reject plaintext `http` when a bearer token would travel over it, unless
/// the operator explicitly acknowledged `allowInsecureHttp`.
fn require_secure_transport(parsed: &reqwest::Url, settings: &Settings) -> Result<(), String> {
    if parsed.scheme() == "http" && !settings.auth_token.is_empty() {
        if !settings.allow_insecure_http {
            return Err(
                "refusing to send an ntfy auth token over plaintext http; use https or set allowInsecureHttp"
                    .to_string(),
            );
        }
        tracing::warn!(
            "ntfy auth token is being sent over plaintext http (allowInsecureHttp acknowledged)"
        );
    }
    Ok(())
}

/// The redacted GET projection. Destination values and the token are never
/// echoed; only their presence is reported.
pub fn public_view(settings: &Settings) -> serde_json::Value {
    serde_json::json!({
        "enabled": settings.enabled,
        "category": "ntfy",
        "hasServerUrl": !settings.server_url.trim().is_empty(),
        "hasTopic": !settings.topic.trim().is_empty(),
        "hasAuthToken": !settings.auth_token.is_empty(),
        "hasUrlToken": !settings.auth_token.is_empty()
            || !settings.server_url.trim().is_empty()
            || !settings.topic.trim().is_empty(),
        "hasEmail": !settings.email.trim().is_empty(),
        "allowInsecureHttp": settings.allow_insecure_http,
        "enabledEvents": settings.enabled_events,
        "minSeverity": settings.min_severity,
    })
}

/// Validate the operator-configured ntfy target and render the publish URL.
/// The URL is syntax-checked here; DNS/SSRF re-checks happen at send time.
pub fn notification_url(server_url: &str, topic: &str) -> Result<String, String> {
    let server_url = if server_url.trim().is_empty() {
        "https://ntfy.sh"
    } else {
        server_url.trim()
    };
    let mut parsed = parse_server_url(server_url)?;
    if topic.is_empty() {
        return Err("ntfy topic is empty".to_string());
    }
    if !valid_topic(topic) {
        return Err("ntfy topic may only contain letters, digits, '-' and '_'".to_string());
    }
    let base_path = parsed.path().trim_end_matches('/').to_string();
    parsed.set_path(&format!("{base_path}/{topic}"));
    Ok(parsed.to_string())
}

/// A transport failure without the publish URL or topic in it.
fn transport_error(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "the ntfy request timed out".to_string()
    } else if e.is_connect() {
        "could not connect to the ntfy server".to_string()
    } else if e.is_redirect() {
        "the ntfy server redirected (redirects are disabled)".to_string()
    } else {
        "the ntfy request failed".to_string()
    }
}

/// A 3xx is a failed delivery: redirects are disabled, so only a 2xx accepted
/// the notification.
fn check_status(status: reqwest::StatusCode) -> Result<(), String> {
    if status.is_success() {
        Ok(())
    } else if status.is_redirection() {
        Err("the ntfy server redirected (redirects are disabled)".to_string())
    } else {
        Err(format!(
            "the ntfy server rejected the notification (HTTP {})",
            status.as_u16()
        ))
    }
}

/// Enforce ntfy's topic charset.
pub fn valid_topic(topic: &str) -> bool {
    topic
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn severity_rank(severity: &str) -> i32 {
    match severity {
        SEVERITY_INFO => 0,
        SEVERITY_WARNING => 1,
        SEVERITY_ERROR => 2,
        SEVERITY_CRITICAL => 3,
        _ => 0,
    }
}

pub fn severity_meets_threshold(severity: &str, threshold: &str) -> bool {
    severity_rank(severity) >= severity_rank(threshold)
}

/// Whether a string is one of the four known severities.
pub fn valid_severity(severity: &str) -> bool {
    matches!(
        severity,
        SEVERITY_INFO | SEVERITY_WARNING | SEVERITY_ERROR | SEVERITY_CRITICAL
    )
}

pub fn severity_to_priority(severity: &str) -> &'static str {
    match severity {
        SEVERITY_INFO => "2",
        SEVERITY_WARNING => "3",
        SEVERITY_ERROR => "4",
        SEVERITY_CRITICAL => "5",
        _ => "3",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_validation_and_topic_charset() {
        assert_eq!(
            notification_url("https://ntfy.sh", "naslos-alerts").unwrap(),
            "https://ntfy.sh/naslos-alerts"
        );
        assert_eq!(
            notification_url("https://1.1.1.1/", "topic").unwrap(),
            "https://1.1.1.1/topic"
        );
        assert!(notification_url("ftp://ntfy.sh", "t").is_err());
        assert!(notification_url("https://ntfy.sh", "bad/topic").is_err());
        assert!(notification_url("https://169.254.169.254", "t").is_err());
        assert!(notification_url("http://127.0.0.1", "t").is_err());
        assert!(notification_url("http://10.0.0.5", "t").is_err());
        assert!(notification_url("http://192.168.1.10", "t").is_err());
        assert!(notification_url("http://100.64.0.1", "t").is_err());
    }

    #[test]
    fn enabled_channel_requires_destination_and_valid_topic() {
        let mut s = Settings {
            enabled: true,
            server_url: String::new(),
            topic: "alerts".into(),
            ..Default::default()
        };
        assert!(validate_settings(&s).is_err());
        s.server_url = "https://ntfy.sh".into();
        s.topic = "bad topic".into();
        assert!(validate_settings(&s).is_err());
        s.topic = "alerts".into();
        assert!(validate_settings(&s).is_ok());
        // A disabled channel may keep an empty destination.
        s.enabled = false;
        s.server_url.clear();
        s.topic.clear();
        assert!(validate_settings(&s).is_ok());
    }

    #[test]
    fn plaintext_http_needs_an_acknowledgement_for_a_token() {
        let mut s = Settings {
            enabled: true,
            server_url: "http://1.1.1.1:8080".into(),
            topic: "alerts".into(),
            auth_token: "secret".into(),
            ..Default::default()
        };
        assert!(validate_settings(&s).is_err());
        s.allow_insecure_http = true;
        assert!(validate_settings(&s).is_ok());
        // Without a token plaintext is allowed.
        s.allow_insecure_http = false;
        s.auth_token.clear();
        assert!(validate_settings(&s).is_ok());
    }

    #[test]
    fn redirect_status_is_not_success() {
        assert!(check_status(reqwest::StatusCode::OK).is_ok());
        assert!(check_status(reqwest::StatusCode::NO_CONTENT).is_ok());
        assert!(check_status(reqwest::StatusCode::FOUND).is_err());
        assert!(check_status(reqwest::StatusCode::MOVED_PERMANENTLY).is_err());
        assert!(check_status(reqwest::StatusCode::BAD_GATEWAY).is_err());
    }

    #[test]
    fn public_view_never_echoes_the_destination_or_token() {
        let s = Settings {
            enabled: true,
            server_url: "https://user:pw@ntfy.example/".into(),
            topic: "private-topic".into(),
            auth_token: "secret".into(),
            ..Default::default()
        };
        let value = public_view(&s).to_string();
        assert!(!value.contains("private-topic"), "{value}");
        assert!(!value.contains("ntfy.example"), "{value}");
        assert!(!value.contains("secret"), "{value}");
        assert!(value.contains("\"hasAuthToken\":true"), "{value}");
        assert!(value.contains("\"category\":\"ntfy\""), "{value}");
    }

    #[test]
    fn severity_threshold_and_priority() {
        assert!(severity_meets_threshold(SEVERITY_ERROR, SEVERITY_WARNING));
        assert!(!severity_meets_threshold(SEVERITY_INFO, SEVERITY_WARNING));
        assert_eq!(severity_to_priority(SEVERITY_CRITICAL), "5");
    }

    #[test]
    fn update_settings_preserves_token() {
        let m = Manager::new("");
        let mut s = m.get_settings();
        s.auth_token = "secret".to_string();
        m.update_settings(s.clone(), Some("secret")).unwrap();
        // None keeps the token.
        m.update_settings(s.clone(), None).unwrap();
        assert_eq!(m.get_settings().auth_token, "secret");
        // Some("") clears it.
        m.update_settings(s, Some("")).unwrap();
        assert_eq!(m.get_settings().auth_token, "");
    }

    #[test]
    fn a_pre_migration_document_offers_new_default_events_once() {
        // A 0.7.80 document: no version, no `eventDefaultsApplied`, and an
        // operator's old list without the UPS ids.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notifications.json");
        std::fs::write(
            &path,
            br#"{"enabled":true,"serverUrl":"https://ntfy.example","topic":"t","enabledEvents":["disk_failure"],"minSeverity":"warning"}"#,
        )
        .unwrap();
        let manager = Manager::new(path.to_str().unwrap());
        let mut enabled = manager.get_settings().enabled_events;
        enabled.sort();
        assert!(enabled.contains(&"disk_failure".to_string()));
        // Every introduced event was appended and recorded. Assert the SMART
        // event and all six UPS ids explicitly so a partial list fails.
        for id in [
            EVENT_SMART_SELFTEST_FAILED,
            EVENT_UPS_ON_BATTERY,
            EVENT_UPS_LOW_BATTERY,
            EVENT_UPS_SHUTDOWN,
            EVENT_UPS_COMMS_LOST,
            EVENT_UPS_POWER_RESTORED,
            EVENT_UPS_SHUTDOWN_FAILED,
            EVENT_BACKUP_FAILURE,
        ] {
            assert!(enabled.contains(&id.to_string()), "missing {id}");
        }
        for event in INTRODUCED_EVENTS {
            assert!(
                enabled.contains(&event.id.to_string()),
                "missing {}",
                event.id
            );
        }
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["version"], SETTINGS_VERSION);
        assert!(saved["eventDefaultsApplied"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == EVENT_UPS_POWER_RESTORED));

        // An operator now opts out; the recorded id stops a re-add even after
        // a reload.
        let mut settings = manager.get_settings();
        settings
            .enabled_events
            .retain(|e| e != EVENT_UPS_POWER_RESTORED);
        manager.update_settings(settings, Some("")).unwrap();
        let reloaded = Manager::new(path.to_str().unwrap());
        assert!(!reloaded
            .get_settings()
            .enabled_events
            .iter()
            .any(|e| e == EVENT_UPS_POWER_RESTORED));
    }

    #[test]
    fn a_migrated_document_is_not_changed_again() {
        let mut enabled = vec!["disk_failure".to_string()];
        let mut applied = Vec::new();
        assert!(migrate_event_defaults(&mut enabled, &mut applied));
        let before = (enabled.clone(), applied.clone());
        assert!(!migrate_event_defaults(&mut enabled, &mut applied));
        assert_eq!((enabled, applied), before);
    }

    #[tokio::test]
    async fn send_test_requires_an_enabled_channel() {
        let m = Manager::new("");
        let error = m.send_test().await.unwrap_err();
        assert!(error.contains("disabled"), "{error}");
    }
}
