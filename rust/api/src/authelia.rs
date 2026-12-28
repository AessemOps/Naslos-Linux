//! Renders the dynamic Authelia SSO fragments (port of `api/internal/authelia`).
//!
//! Authelia reads its configuration only at startup and validates
//! `access_control` as one file, so a change also restarts the workload (the
//! cluster sync arrives in a later slice).

use base64::Engine;

/// The ConfigMap keys the chart mounts at `/config-sso`.
pub const COOKIES_KEY: &str = "cookies.yml";
pub const RULES_KEY: &str = "rules.yml";
/// The Secret key the chart mounts at `/config-notifier` (FR-IDN-22).
pub const NOTIFIER_KEY: &str = "notifier.yml";

const FILESYSTEM_NOTIFIER: &str = "\
notifier:
  disable_startup_check: false
  filesystem:
    filename: /config/notification.txt
";

/// Render the Authelia `notifier` block from the API-owned SMTP alert channel
/// settings. When SMTP is not configured (or its settings are unusable) the
/// filesystem notifier stays the fallback, exactly as before this feature.
/// The rendered block is a whole `notifier` mapping and replaces the chart's
/// static block, so Authelia never sees two notifier providers at once.
pub fn notifier_fragment(smtp: &crate::smtp::Settings) -> String {
    let usable = smtp.enabled
        && !smtp.host.is_empty()
        && !smtp.from.is_empty()
        && crate::smtp::validate_fields(smtp).is_ok();
    if !usable {
        return FILESYSTEM_NOTIFIER.to_string();
    }

    let scheme = match smtp.tls.as_str() {
        "implicit" => "submissions",
        "starttls" => "submission",
        _ => "smtp",
    };
    let host = if smtp.host.contains(':') {
        // IPv6 literals need brackets in the address URL.
        format!("[{}]", smtp.host)
    } else {
        smtp.host.clone()
    };
    let address = format!("{scheme}://{host}:{}", smtp.port);
    let plaintext = smtp.tls == "none";

    let mut out = String::new();
    out.push_str("notifier:\n");
    // The startup check connects to the relay, and a transient outage must not
    // crash-loop Authelia and take authentication down with it.
    out.push_str("  disable_startup_check: true\n");
    out.push_str("  smtp:\n");
    out.push_str(&format!("    address: {}\n", quote(&address)));
    out.push_str("    timeout: 5s\n");
    if !smtp.username.is_empty() {
        out.push_str(&format!("    username: {}\n", quote(&smtp.username)));
    }
    if !smtp.password.is_empty() {
        out.push_str(&format!("    password: {}\n", quote(&smtp.password)));
    }
    out.push_str(&format!("    sender: {}\n", quote(&smtp.from)));
    out.push_str("    identifier: 'localhost'\n");
    out.push_str("    subject: '[Naslos] {title}'\n");
    out.push_str(&format!("    disable_require_tls: {plaintext}\n"));
    out.push_str(&format!("    disable_starttls: {plaintext}\n"));
    out.push_str("    tls:\n      minimum_version: 'TLS1.2'\n");
    out
}

/// A JSON string literal is a valid YAML double-quoted scalar, including for a
/// password with metacharacters. `{{` is escaped with a template action because
/// Authelia renders every config file (including this fragment) through its Go
/// template filter before parsing it as YAML. The action uses a backtick raw
/// string so the escape itself adds no `"` to the YAML scalar.
fn quote(value: &str) -> String {
    let quoted = serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string());
    quoted.replace("{{", "{{ `{{` }}")
}

/// Serialises and coalesces Authelia notifier reconciles (FR-IDN-22).
///
/// A change bumps a version; a drain applies the *current* desired fragment,
/// then re-checks the version and repeats, so a save that races a delete can
/// never leave the removed relay behind in the Secret. Because each iteration
/// re-reads the live settings, the last save/delete wins deterministically.
#[derive(Default)]
pub struct NotifierQueue {
    /// Held for the whole get-secret/patch-secret/delete-pod sequence so only
    /// one reconcile touches the cluster at a time.
    gate: tokio::sync::Mutex<()>,
    version: std::sync::atomic::AtomicU64,
}

impl NotifierQueue {
    /// Signal that the desired fragment may have changed, superseding any
    /// in-flight or not-yet-applied reconcile. Returns the new version.
    pub fn bump(&self) -> u64 {
        self.version
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1
    }

    /// Apply the current desired fragment, waiting for any in-flight reconcile.
    /// If the settings change while a write is running, the newer fragment is
    /// applied too before this returns.
    pub async fn drain<D, S, Fut>(&self, desired: D, sync: S) -> Result<(), String>
    where
        D: Fn() -> String,
        S: Fn(String) -> Fut,
        Fut: std::future::Future<Output = Result<(), String>>,
    {
        let _gate = self.gate.lock().await;
        loop {
            let version = self.version.load(std::sync::atomic::Ordering::SeqCst);
            sync(desired()).await?;
            if self.version.load(std::sync::atomic::Ordering::SeqCst) == version {
                return Ok(());
            }
            // A newer change arrived during the write: apply it too so the
            // last submit always wins.
        }
    }
}

/// The process-wide notifier queue (a single API instance owns the cluster
/// writes). A static keeps every submit/drain, request-time or startup, on the
/// same lock without threading a new field through `AppState`.
pub fn notifier_queue() -> &'static NotifierQueue {
    static QUEUE: std::sync::OnceLock<NotifierQueue> = std::sync::OnceLock::new();
    QUEUE.get_or_init(NotifierQueue::default)
}

/// Push the API-rendered notifier block into the Authelia pod. Called at API
/// startup and whenever the SMTP alert settings change so a web upgrade (which
/// re-renders the chart but keeps the API-owned Secret) converges again.
pub async fn reconcile_notifier(state: &crate::state::AppState) -> Result<(), String> {
    notifier_queue().bump();
    drain_notifier(state).await
}

/// Apply the newest queued notifier fragment through the state's syncer.
pub async fn drain_notifier(state: &crate::state::AppState) -> Result<(), String> {
    let Some(syncer) = state.sso.clone() else {
        return Ok(());
    };
    notifier_queue()
        .drain(
            || notifier_fragment(&state.smtp.get_settings()),
            |fragment| {
                let syncer = syncer.clone();
                async move { syncer.sync_notifier(&fragment).await }
            },
        )
        .await
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct Cookie {
    domain: String,
    authelia_url: String,
    default_redirection_url: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct Rule {
    domain: String,
    policy: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    subject: Option<Vec<String>>,
}

const ADMIN_GROUP_SUBJECT: &str = "group:naslos_admins";

fn rule(domain: String, policy: &str, admins: bool) -> Rule {
    Rule {
        domain,
        policy: policy.to_string(),
        subject: admins.then(|| vec![ADMIN_GROUP_SUBJECT.to_string()]),
    }
}

/// Render `cookies.yml` and `rules.yml` for the effective SSO list. The first
/// domain is the primary: its apex rules come from the static chart config, so
/// only non-primary apexes are emitted here. Every domain's wildcard (and every
/// non-primary apex) gets a `group:naslos_admins` `two_factor` rule AHEAD of
/// the `one_factor` catch-all, because the parent-scoped session cookie also
/// makes `nas.<domain>` and every app subdomain an admin-API path. Exact raw
/// IP rescue hosts get a cookie and exact-host rules (no wildcard) so the
/// no-managed-domain dashboard can authenticate.
pub fn fragments(domains: &[String]) -> Result<(String, String), String> {
    fragments_with_hosts(domains, &[])
}

/// Render the SSO fragments with extra exact hosts (the raw NetBird IP for the
/// D8 rescue dashboard). IP hosts have no wildcard rule; they get an exact
/// cookie and admin-two-factor-before-one-factor rules like the SSO apexes.
pub fn fragments_with_hosts(
    domains: &[String],
    raw_hosts: &[String],
) -> Result<(String, String), String> {
    let mut cookies: Vec<Cookie> = domains
        .iter()
        .map(|d| Cookie {
            domain: d.clone(),
            authelia_url: format!("https://{d}/authelia/"),
            default_redirection_url: format!("https://{d}/"),
        })
        .collect();
    for host in raw_hosts {
        let host = host.trim();
        if host.is_empty() || cookies.iter().any(|cookie| cookie.domain == host) {
            continue;
        }
        cookies.push(Cookie {
            domain: host.to_string(),
            authelia_url: format!("https://{host}/authelia/"),
            default_redirection_url: format!("https://{host}/"),
        });
    }

    let primary = domains.first().cloned().unwrap_or_default();
    let mut rules: Vec<Rule> = Vec::with_capacity(domains.len() * 4 + raw_hosts.len() * 2);
    // Non-primary promoted apex: admins need 2FA before the catch-all.
    for d in domains {
        if *d != primary {
            rules.push(rule(d.clone(), "two_factor", true));
            rules.push(rule(d.clone(), "one_factor", false));
        }
    }
    // Every app subdomain and `nas.<domain>`: admins 2FA first, then users.
    for d in domains {
        rules.push(rule(format!("*.{d}"), "two_factor", true));
    }
    for host in raw_hosts {
        let host = host.trim();
        if host.is_empty() {
            continue;
        }
        rules.push(rule(host.to_string(), "two_factor", true));
        rules.push(rule(host.to_string(), "one_factor", false));
    }
    for d in domains {
        rules.push(rule(format!("*.{d}"), "one_factor", false));
    }

    let cookies_yaml =
        serde_yaml::to_string(&cookies).map_err(|e| format!("encoding cookies.yml: {e}"))?;
    let rules_yaml =
        serde_yaml::to_string(&rules).map_err(|e| format!("encoding rules.yml: {e}"))?;
    Ok((cookies_yaml, rules_yaml))
}

/// Pushes the SSO fragments into the cluster.
#[async_trait::async_trait]
pub trait Syncer: Send + Sync {
    async fn sync(&self, domains: &[String], raw_hosts: &[String]) -> Result<(), String>;
    /// Replace the API-owned notifier fragment and restart Authelia when it
    /// changed (FR-IDN-22).
    async fn sync_notifier(&self, fragment: &str) -> Result<(), String>;
}

/// A syncer over the bundled `kubectl` client.
pub struct KubeSyncer {
    client: std::sync::Arc<crate::kube::Client>,
    namespace: String,
    config_map: String,
    notifier_secret: String,
    pod: String,
}

impl KubeSyncer {
    pub fn new(client: std::sync::Arc<crate::kube::Client>, namespace: &str) -> Self {
        Self {
            client,
            namespace: namespace.to_string(),
            config_map: std::env::var("AUTHELIA_SSO_CONFIGMAP")
                .unwrap_or_else(|_| "naslos-authelia-sso".to_string()),
            notifier_secret: std::env::var("AUTHELIA_NOTIFIER_SECRET")
                .unwrap_or_else(|_| "naslos-authelia-notifier".to_string()),
            pod: std::env::var("AUTHELIA_POD").unwrap_or_else(|_| "naslos-authelia-0".to_string()),
        }
    }
}

#[async_trait::async_trait]
impl Syncer for KubeSyncer {
    async fn sync(&self, domains: &[String], raw_hosts: &[String]) -> Result<(), String> {
        let (cookies, rules) = fragments_with_hosts(domains, raw_hosts)
            .map_err(|e| format!("rendering SSO fragments: {e}"))?;
        let current = self
            .client
            .get_json("configmap", &self.config_map, &self.namespace)
            .await?;
        let Some(current) = current else {
            // The chart seeds this ConfigMap; do not create it here.
            return Err(format!(
                "SSO ConfigMap {}/{} is missing; reinstall the chart to seed it",
                self.namespace, self.config_map
            ));
        };
        let data = current.get("data").cloned().unwrap_or_default();
        let existing_cookies = data.get(COOKIES_KEY).and_then(|v| v.as_str()).unwrap_or("");
        let existing_rules = data.get(RULES_KEY).and_then(|v| v.as_str()).unwrap_or("");
        if fragments_equal(existing_cookies, &cookies) && fragments_equal(existing_rules, &rules) {
            return Ok(());
        }
        let patch = serde_json::json!({ "data": { COOKIES_KEY: cookies, RULES_KEY: rules } });
        self.client
            .patch_merge("configmap", &self.config_map, &self.namespace, &patch)
            .await?;
        // Deleting the pod keeps the API's write scope to the ConfigMap.
        self.client.delete_pod(&self.pod, &self.namespace).await
    }

    async fn sync_notifier(&self, fragment: &str) -> Result<(), String> {
        let current = self
            .client
            .get_json("secret", &self.notifier_secret, &self.namespace)
            .await?;
        let Some(current) = current else {
            // Not seeded yet (for example the chart that ships this feature has
            // not been installed). Leave creation to Helm: writing it here
            // would strip Helm's ownership metadata and break the next
            // upgrade. The pod template mounts the chart's Secret, so nothing
            // starts without it anyway.
            tracing::warn!(
                "Authelia notifier Secret {}/{} is not present yet; the chart seeds the filesystem fallback",
                self.namespace,
                self.notifier_secret
            );
            return Ok(());
        };
        let data = current.get("data").cloned().unwrap_or_default();
        let encoded = data
            .get(NOTIFIER_KEY)
            .and_then(|value| value.as_str())
            .unwrap_or("");
        let existing = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .unwrap_or_default();
        if String::from_utf8_lossy(&existing).trim() == fragment.trim() {
            return Ok(());
        }
        let encoded = base64::engine::general_purpose::STANDARD.encode(fragment.as_bytes());
        let patch = serde_json::json!({ "data": { NOTIFIER_KEY: encoded } });
        self.client
            .patch_merge("secret", &self.notifier_secret, &self.namespace, &patch)
            .await?;
        self.client.delete_pod(&self.pod, &self.namespace).await
    }
}

/// Whether the stored fragment is semantically the same as the desired one.
fn fragments_equal(existing: &str, desired: &str) -> bool {
    if existing.is_empty() {
        return false;
    }
    let got: Result<Vec<serde_yaml::Value>, _> = serde_yaml::from_str(existing);
    let want: Result<Vec<serde_yaml::Value>, _> = serde_yaml::from_str(desired);
    match (got, want) {
        (Ok(g), Ok(w)) => g == w,
        _ => false,
    }
}

#[cfg(test)]
mod notifier_queue_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// Last-write-wins: a save followed by a delete (both before the drain
    /// applies anything) writes only the delete.
    #[tokio::test]
    async fn a_superseded_fragment_is_never_written() {
        let queue = NotifierQueue::default();
        let written = Arc::new(Mutex::new(Vec::<String>::new()));
        let desired = Arc::new(Mutex::new("smtp-relay".to_string()));

        // Save, then delete, before any drain runs.
        queue.bump();
        *desired.lock().unwrap() = "filesystem".to_string();
        queue.bump();

        let sunk = written.clone();
        let want = desired.clone();
        queue
            .drain(
                || want.lock().unwrap().clone(),
                |fragment| {
                    let sunk = sunk.clone();
                    async move {
                        sunk.lock().unwrap().push(fragment);
                        Ok(())
                    }
                },
            )
            .await
            .unwrap();
        assert_eq!(*written.lock().unwrap(), vec!["filesystem".to_string()]);
    }

    /// A save that is still writing when a delete arrives must not leave the
    /// relay behind: the drain re-reads the settings and applies the newer
    /// fragment, so the final write is the delete.
    #[tokio::test]
    async fn a_later_change_wins_even_while_a_write_is_in_flight() {
        let queue = Arc::new(NotifierQueue::default());
        let written = Arc::new(Mutex::new(Vec::<String>::new()));
        let desired = Arc::new(Mutex::new("smtp-relay".to_string()));
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let writes = Arc::new(AtomicUsize::new(0));

        queue.bump();
        let drain_queue = queue.clone();
        let drain_written = written.clone();
        let drain_desired = desired.clone();
        let drain_started = started.clone();
        let drain_release = release.clone();
        let drain_writes = writes.clone();
        let drain = tokio::spawn(async move {
            drain_queue
                .drain(
                    || drain_desired.lock().unwrap().clone(),
                    |fragment| {
                        let written = drain_written.clone();
                        let started = drain_started.clone();
                        let release = drain_release.clone();
                        let writes = drain_writes.clone();
                        async move {
                            written.lock().unwrap().push(fragment);
                            // Only the first (save) write blocks; the second
                            // (delete) applies immediately.
                            if writes.fetch_add(1, Ordering::SeqCst) == 0 {
                                started.notify_one();
                                release.notified().await;
                            }
                            Ok(())
                        }
                    },
                )
                .await
        });

        // Wait until the first (save) write is in flight, then enqueue the
        // delete, then let the write finish.
        started.notified().await;
        *desired.lock().unwrap() = "filesystem".to_string();
        queue.bump();
        release.notify_one();
        drain.await.unwrap().unwrap();

        let writes = written.lock().unwrap().clone();
        assert_eq!(writes.first().map(String::as_str), Some("smtp-relay"));
        assert_eq!(
            writes.last().map(String::as_str),
            Some("filesystem"),
            "the last change must be the final write: {writes:?}"
        );
    }
}

#[cfg(test)]
mod reconciler_tests {
    use super::*;

    #[test]
    fn fragments_equal_ignores_quoting() {
        let a = "- domain: \"naslos.local\"\n  authelia_url: \"https://naslos.local/authelia/\"\n  default_redirection_url: \"https://naslos.local/\"\n";
        let b = "domain: naslos.local\nauthelia_url: https://naslos.local/authelia/\ndefault_redirection_url: https://naslos.local/\n";
        let desired = "- domain: naslos.local\n  authelia_url: https://naslos.local/authelia/\n  default_redirection_url: https://naslos.local/\n";
        assert!(fragments_equal(a, desired));
        // `b` is a mapping, not a sequence, so it does not match.
        assert!(!fragments_equal(b, desired));
        assert!(!fragments_equal("", desired));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookie_and_rule_shape() {
        let (cookies, rules) =
            fragments(&["naslos.local".into(), "media.example.com".into()]).unwrap();
        let parsed: Vec<serde_yaml::Value> = serde_yaml::from_str(&cookies).unwrap();
        assert_eq!(parsed.len(), 2);
        let first = &parsed[0];
        assert_eq!(first["domain"], "naslos.local");
        assert_eq!(first["authelia_url"], "https://naslos.local/authelia/");
        assert_eq!(first["default_redirection_url"], "https://naslos.local/");

        // The primary apex is not repeated; the non-primary apex and every
        // wildcard are present.
        assert!(!rules.contains("domain: naslos.local\n"));
        for want in [
            "domain: media.example.com\n  policy: one_factor",
            "domain: '*.naslos.local'\n  policy: one_factor",
            "domain: '*.media.example.com'\n  policy: one_factor",
        ] {
            assert!(rules.contains(want), "rules missing {want:?}:\n{rules}");
        }
    }

    #[test]
    fn cookie_and_rule_cover_nas_subdomain_for_primary_and_promoted_domains() {
        let (cookies, rules) =
            fragments(&["example.test".into(), "promoted.example.net".into()]).unwrap();
        let parsed: Vec<serde_yaml::Value> = serde_yaml::from_str(&cookies).unwrap();
        for domain in ["example.test", "promoted.example.net"] {
            let cookie = parsed
                .iter()
                .find(|entry| entry["domain"] == domain)
                .unwrap_or_else(|| panic!("missing cookie domain {domain}"));
            // A cookie Domain attribute covers every subdomain per RFC 6265,
            // so this cookie is sent to nas.<domain> as well.
            assert_eq!(
                cookie["authelia_url"],
                format!("https://{domain}/authelia/")
            );
            let nas = format!("nas.{domain}");
            assert!(nas.ends_with(&format!(".{domain}")));
            assert!(rules.contains(&format!("domain: '*.{domain}'")));
        }
        // Both the promoted apex and wildcard rules cover nas.<domain>.
        assert!(rules.contains("domain: promoted.example.net\n  policy: one_factor"));
    }

    fn policy_for(rules: &str, host: &str, groups: &[&str]) -> Option<String> {
        let parsed: Vec<serde_yaml::Value> = serde_yaml::from_str(rules).unwrap();
        for rule in parsed {
            let domain = rule["domain"].as_str().unwrap_or("");
            let matched = if let Some(suffix) = domain.strip_prefix("*.") {
                host.ends_with(&format!(".{suffix}"))
            } else {
                host.eq_ignore_ascii_case(domain)
            };
            if !matched {
                continue;
            }
            if let Some(subjects) = rule.get("subject").and_then(|v| v.as_sequence()) {
                let subject_ok = subjects.iter().any(|subject| {
                    let subject = subject.as_str().unwrap_or("");
                    subject
                        .strip_prefix("group:")
                        .is_some_and(|group| groups.contains(&group))
                });
                if !subject_ok {
                    continue;
                }
            }
            return rule["policy"].as_str().map(str::to_string);
        }
        None
    }

    #[test]
    fn admin_two_factor_rules_precede_every_one_factor_catch_all() {
        let (_, rules) = fragments_with_hosts(
            &["example.test".into(), "promoted.example.net".into()],
            &["100.64.7.9".into()],
        )
        .unwrap();
        let parsed: Vec<serde_yaml::Value> = serde_yaml::from_str(&rules).unwrap();
        let position = |domain: &str, policy: &str, admin: bool| {
            parsed
                .iter()
                .position(|rule| {
                    rule["domain"] == domain
                        && rule["policy"] == policy
                        && rule["subject"].is_sequence() == admin
                })
                .unwrap_or_else(|| {
                    panic!(
                        "missing rule {domain} {policy} admin={admin}:
{rules}"
                    )
                })
        };
        for domain in ["example.test", "promoted.example.net"] {
            let wildcard = format!("*.{domain}");
            assert!(
                position(&wildcard, "two_factor", true) < position(&wildcard, "one_factor", false),
                "admin two_factor must precede wildcard one_factor for {domain}"
            );
            // A password-only admin reaches nas.<domain> and an app subdomain
            // only via two_factor, not the one_factor catch-all.
            for host in [format!("nas.{domain}"), format!("app.{domain}")] {
                assert_eq!(
                    policy_for(&rules, &host, &["naslos_admins"]).as_deref(),
                    Some("two_factor"),
                    "admin on {host}"
                );
                assert_eq!(
                    policy_for(&rules, &host, &["naslos_users"]).as_deref(),
                    Some("one_factor"),
                    "non-admin on {host}"
                );
            }
        }
        // Promoted apex also has the admin subject before one_factor.
        assert!(
            position("promoted.example.net", "two_factor", true)
                < position("promoted.example.net", "one_factor", false)
        );
        assert_eq!(
            policy_for(&rules, "promoted.example.net", &["naslos_admins"]).as_deref(),
            Some("two_factor")
        );
        assert!(
            position("100.64.7.9", "two_factor", true)
                < position("100.64.7.9", "one_factor", false)
        );
        assert_eq!(
            policy_for(&rules, "100.64.7.9", &["naslos_admins"]).as_deref(),
            Some("two_factor")
        );
    }

    #[test]
    fn raw_ip_host_gets_an_exact_cookie_and_no_wildcard_rules() {
        let (cookies, rules) =
            fragments_with_hosts(&["example.test".into()], &["100.64.7.9".into()]).unwrap();
        let parsed: Vec<serde_yaml::Value> = serde_yaml::from_str(&cookies).unwrap();
        let ip_cookie = parsed
            .iter()
            .find(|entry| entry["domain"] == "100.64.7.9")
            .expect("raw IP cookie");
        assert_eq!(ip_cookie["authelia_url"], "https://100.64.7.9/authelia/");
        assert_eq!(ip_cookie["default_redirection_url"], "https://100.64.7.9/");
        assert!(!rules.contains("*.100.64.7.9"));
        assert_eq!(
            policy_for(&rules, "100.64.7.9", &["naslos_admins"]).as_deref(),
            Some("two_factor")
        );
    }

    #[test]
    fn primary_only() {
        let (cookies, rules) = fragments(&["naslos.local".into()]).unwrap();
        assert!(cookies.contains("domain: naslos.local"));
        assert!(!rules.contains("domain: naslos.local\n"));
        assert!(rules.contains("domain: '*.naslos.local'"));
    }

    #[test]
    fn zero_domains_is_empty_list() {
        let (cookies, rules) = fragments(&[]).unwrap();
        assert_eq!(cookies.trim(), "[]");
        assert_eq!(rules.trim(), "[]");
    }
}

#[cfg(test)]
mod notifier_tests {
    use super::*;
    use crate::smtp::Settings;

    fn smtp() -> Settings {
        Settings {
            enabled: true,
            host: "mail.example.com".into(),
            port: 587,
            tls: "starttls".into(),
            username: "naslos".into(),
            password: "s3cr\"et".into(),
            from: "naslos@example.com".into(),
            to: vec!["admin@example.com".into()],
            ..Default::default()
        }
    }

    fn parsed(fragment: &str) -> serde_yaml::Value {
        serde_yaml::from_str(fragment).expect("the fragment must be valid YAML")
    }

    #[test]
    fn no_smtp_keeps_the_filesystem_fallback() {
        let fragment = notifier_fragment(&Settings::default());
        assert!(fragment.contains("filesystem:"));
        assert!(!fragment.contains("smtp:"));
        let value = parsed(&fragment);
        assert_eq!(
            value["notifier"]["filesystem"]["filename"],
            "/config/notification.txt"
        );
        assert!(!fragment.contains("\n  smtp:"));
    }

    #[test]
    fn an_enabled_but_incomplete_channel_falls_back_safely() {
        let settings = Settings {
            enabled: true,
            host: "mail.example.com".into(),
            from: String::new(),
            ..Default::default()
        };
        let fragment = notifier_fragment(&settings);
        assert!(
            fragment.contains("filesystem:"),
            "an incomplete SMTP channel must never produce an invalid notifier block"
        );
    }

    #[test]
    fn starttls_maps_to_the_submission_scheme() {
        let fragment = notifier_fragment(&smtp());
        let value = parsed(&fragment);
        let smtp = &value["notifier"]["smtp"];
        assert_eq!(smtp["address"], "submission://mail.example.com:587");
        assert_eq!(smtp["username"], "naslos");
        assert_eq!(smtp["password"], "s3cr\"et");
        assert_eq!(smtp["sender"], "naslos@example.com");
        assert_eq!(smtp["disable_require_tls"], false);
        assert_eq!(smtp["disable_starttls"], false);
        // Authentication must never disable the notifier's startup check by
        // accident: the SMTP path intentionally skips it to avoid a crash-loop.
        assert_eq!(value["notifier"]["disable_startup_check"], true);
    }

    #[test]
    fn implicit_tls_and_plaintext_use_the_right_scheme_and_switches() {
        let mut implicit = smtp();
        implicit.tls = "implicit".into();
        implicit.port = 465;
        let value = parsed(&notifier_fragment(&implicit));
        assert_eq!(
            value["notifier"]["smtp"]["address"],
            "submissions://mail.example.com:465"
        );

        let mut plain = smtp();
        plain.tls = "none".into();
        plain.port = 25;
        plain.username = String::new();
        plain.password = String::new();
        let fragment = notifier_fragment(&plain);
        let value = parsed(&fragment);
        assert_eq!(
            value["notifier"]["smtp"]["address"],
            "smtp://mail.example.com:25"
        );
        assert_eq!(value["notifier"]["smtp"]["disable_require_tls"], true);
        assert_eq!(value["notifier"]["smtp"]["disable_starttls"], true);
        assert!(!fragment.contains("\n    username:"));
    }

    #[test]
    fn the_fragment_always_has_one_provider() {
        for settings in [Settings::default(), smtp()] {
            let fragment = notifier_fragment(&settings);
            let value = parsed(&fragment);
            let notifier = value["notifier"].as_mapping().expect("a notifier mapping");
            let providers = ["filesystem", "smtp"]
                .iter()
                .filter(|key| notifier.contains_key(*key))
                .count();
            assert_eq!(providers, 1, "Authelia accepts exactly one notifier");
        }
    }

    #[test]
    fn a_password_with_template_markers_is_escaped_for_the_filter() {
        let mut settings = smtp();
        settings.password = "pre{{post".into();
        let fragment = notifier_fragment(&settings);
        assert!(
            fragment.contains("pre{{ `{{` }}post"),
            "the Go template filter must not interpret a password: {fragment}"
        );
        // The rendered value keeps the literal markers and nothing else.
        let rendered = fragment.replace("{{ `{{` }}", "{{");
        let value = parsed(&rendered);
        assert_eq!(value["notifier"]["smtp"]["password"], "pre{{post");
    }
}
