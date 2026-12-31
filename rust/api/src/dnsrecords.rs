//! Automatic CNAME records for exposed apps (FR-DNS-09).
//!
//! Only records the platform created are updated or deleted. A pre-existing
//! CNAME with the desired target is adopted; any other record at the name is a
//! conflict and is left untouched. Credentials come from the base domain's
//! cert-manager Secret (OVH ZoneDNS keys or a Cloudflare API token).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde::Serialize;

use crate::apps::{AppDns, DnsState, Record};
use crate::certs::Domain;
use crate::ddns;
use crate::kube;

/// Supported providers, in the order the UI lists them.
pub const SUPPORTED_PROVIDERS: [&str; 2] = ["ovh", "cloudflare"];

/// Whether a domain's provider can create app records.
pub fn provider_supported(provider: &str) -> bool {
    SUPPORTED_PROVIDERS.contains(&provider)
}

/// One record at the app's name (all types, so conflicts are visible).
#[derive(Debug, Clone, Default, Serialize)]
pub struct ZoneRecord {
    pub id: String,
    #[serde(rename = "type")]
    pub record_type: String,
    pub target: String,
}

/// Provider-specific record operations.
#[async_trait::async_trait]
pub trait RecordApi: Send + Sync {
    /// Whether the account serves this zone.
    async fn zone_exists(&self, zone: &str) -> Result<bool, String>;
    /// Every record at `fqdn` (not filtered by type).
    async fn find(&self, zone: &str, fqdn: &str) -> Result<Vec<ZoneRecord>, String>;
    async fn create_cname(&self, zone: &str, fqdn: &str, target: &str) -> Result<String, String>;
    async fn update_cname(&self, zone: &str, id: &str, target: &str) -> Result<(), String>;
    async fn create_a(&self, zone: &str, fqdn: &str, ip: &str) -> Result<String, String>;
    async fn update_a(&self, zone: &str, id: &str, ip: &str) -> Result<(), String>;
    async fn delete(&self, zone: &str, id: &str) -> Result<(), String>;
    /// Ask the provider to publish the zone (OVH); a no-op elsewhere.
    async fn refresh(&self, zone: &str) -> Result<(), String>;
}

#[async_trait::async_trait]
impl RecordApi for std::sync::Arc<dyn RecordApi> {
    async fn zone_exists(&self, zone: &str) -> Result<bool, String> {
        (**self).zone_exists(zone).await
    }
    async fn find(&self, zone: &str, fqdn: &str) -> Result<Vec<ZoneRecord>, String> {
        (**self).find(zone, fqdn).await
    }
    async fn create_cname(&self, zone: &str, fqdn: &str, target: &str) -> Result<String, String> {
        (**self).create_cname(zone, fqdn, target).await
    }
    async fn update_cname(&self, zone: &str, id: &str, target: &str) -> Result<(), String> {
        (**self).update_cname(zone, id, target).await
    }
    async fn create_a(&self, zone: &str, fqdn: &str, ip: &str) -> Result<String, String> {
        (**self).create_a(zone, fqdn, ip).await
    }
    async fn update_a(&self, zone: &str, id: &str, ip: &str) -> Result<(), String> {
        (**self).update_a(zone, id, ip).await
    }
    async fn delete(&self, zone: &str, id: &str) -> Result<(), String> {
        (**self).delete(zone, id).await
    }
    async fn refresh(&self, zone: &str) -> Result<(), String> {
        (**self).refresh(zone).await
    }
}

fn read_body(body: &str) -> String {
    body.chars().take(400).collect()
}

fn normalize_target(target: &str) -> String {
    target.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// A CNAME record absolute for OVH (`fqdn.`).
fn absolute(target: &str) -> String {
    format!("{}.", target.trim().trim_end_matches('.'))
}

// ---- OVH ZoneDNS ---------------------------------------------------------

pub struct OvhRecords {
    client: reqwest::Client,
    base: String,
    application_key: String,
    application_secret: String,
    consumer_key: String,
}

impl OvhRecords {
    pub fn new(
        client: reqwest::Client,
        base: &str,
        application_key: &str,
        application_secret: &str,
        consumer_key: &str,
    ) -> Self {
        Self {
            client,
            base: base.trim_end_matches('/').to_string(),
            application_key: application_key.to_string(),
            application_secret: application_secret.to_string(),
            consumer_key: consumer_key.to_string(),
        }
    }

    async fn call(&self, method: &str, url: &str, body: &str) -> Result<(u16, String), String> {
        let ts = chrono::Utc::now().timestamp();
        let signature = ddns::drivers::ovh_signature(
            &self.application_secret,
            &self.consumer_key,
            method,
            url,
            body,
            ts,
        );
        let m = reqwest::Method::from_bytes(method.as_bytes()).map_err(|e| e.to_string())?;
        let resp = self
            .client
            .request(m, url)
            .header("X-Ovh-Application", &self.application_key)
            .header("X-Ovh-Consumer", &self.consumer_key)
            .header("X-Ovh-Timestamp", ts.to_string())
            .header("X-Ovh-Signature", signature)
            .header("Content-Type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        Ok((status, read_body(&text)))
    }

    fn zone_url(&self, zone: &str) -> String {
        format!("{}/domain/zone/{}", self.base, urlencode(zone))
    }
}

use crate::ddns::drivers::record_id;

#[async_trait::async_trait]
impl RecordApi for OvhRecords {
    async fn zone_exists(&self, zone: &str) -> Result<bool, String> {
        // The cert-manager app key is granted `/domain/zone/<zone>/*`, not the
        // zone root (which answers 403 for an existing zone too), so probe the
        // apex record list. OVH wants an empty `subDomain` for the apex and
        // answers 403/404 for a zone outside the key's scope.
        let url = format!("{}/record?subDomain=", self.zone_url(zone));
        let (status, body) = self.call("GET", &url, "").await?;
        match status {
            200 => Ok(true),
            403 | 404 => Ok(false),
            _ => Err(format!("OVH returned HTTP {status}: {}", body.trim())),
        }
    }

    async fn find(&self, zone: &str, fqdn: &str) -> Result<Vec<ZoneRecord>, String> {
        let label = ddns::zone_label(zone, fqdn);
        let list_url = format!(
            "{}/record?subDomain={}",
            self.zone_url(zone),
            urlencode(&label)
        );
        let (status, body) = self.call("GET", &list_url, "").await?;
        if status != 200 {
            return Err(format!("OVH returned HTTP {status}: {}", body.trim()));
        }
        let ids: Vec<serde_json::Value> =
            serde_json::from_str(&body).map_err(|e| format!("parsing the OVH record list: {e}"))?;
        let mut out = Vec::new();
        for id in ids.iter().filter_map(record_id) {
            let detail_url = format!("{}/record/{}", self.zone_url(zone), urlencode(&id));
            let (status, detail) = self.call("GET", &detail_url, "").await?;
            if status == 404 {
                continue;
            }
            if status != 200 {
                return Err(format!("OVH returned HTTP {status}: {}", detail.trim()));
            }
            let value: serde_json::Value =
                serde_json::from_str(&detail).map_err(|e| format!("parsing an OVH record: {e}"))?;
            out.push(ZoneRecord {
                id,
                record_type: value
                    .get("fieldType")
                    .and_then(|t| t.as_str())
                    .unwrap_or("")
                    .to_uppercase(),
                target: value
                    .get("target")
                    .and_then(|t| t.as_str())
                    .unwrap_or("")
                    .to_string(),
            });
        }
        Ok(out)
    }

    async fn create_cname(&self, zone: &str, fqdn: &str, target: &str) -> Result<String, String> {
        let label = ddns::zone_label(zone, fqdn);
        let body = serde_json::json!({
            "fieldType": "CNAME",
            "subDomain": label,
            "target": absolute(target),
            "ttl": 0,
        })
        .to_string();
        let url = format!("{}/record", self.zone_url(zone));
        let (status, text) = self.call("POST", &url, &body).await?;
        if !(200..300).contains(&status) {
            return Err(format!("OVH returned HTTP {status}: {}", text.trim()));
        }
        let value: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| format!("parsing the OVH create response: {e}"))?;
        record_id(&value).ok_or_else(|| "OVH did not return a record id".to_string())
    }

    async fn update_cname(&self, zone: &str, id: &str, target: &str) -> Result<(), String> {
        let body = serde_json::json!({ "target": absolute(target), "ttl": 0 }).to_string();
        let url = format!("{}/record/{}", self.zone_url(zone), urlencode(id));
        let (status, text) = self.call("PUT", &url, &body).await?;
        if !(200..300).contains(&status) {
            return Err(format!("OVH returned HTTP {status}: {}", text.trim()));
        }
        Ok(())
    }

    async fn create_a(&self, zone: &str, fqdn: &str, ip: &str) -> Result<String, String> {
        let label = ddns::zone_label(zone, fqdn);
        let body = serde_json::json!({
            "fieldType": "A",
            "subDomain": label,
            "target": ip.trim(),
            "ttl": 0,
        })
        .to_string();
        let url = format!("{}/record", self.zone_url(zone));
        let (status, text) = self.call("POST", &url, &body).await?;
        if !(200..300).contains(&status) {
            return Err(format!("OVH returned HTTP {status}: {}", text.trim()));
        }
        let value: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| format!("parsing the OVH create response: {e}"))?;
        record_id(&value).ok_or_else(|| "OVH did not return a record id".to_string())
    }

    async fn update_a(&self, zone: &str, id: &str, ip: &str) -> Result<(), String> {
        let body = serde_json::json!({ "target": ip.trim(), "ttl": 0 }).to_string();
        let url = format!("{}/record/{}", self.zone_url(zone), urlencode(id));
        let (status, text) = self.call("PUT", &url, &body).await?;
        if !(200..300).contains(&status) {
            return Err(format!("OVH returned HTTP {status}: {}", text.trim()));
        }
        Ok(())
    }

    async fn delete(&self, zone: &str, id: &str) -> Result<(), String> {
        let url = format!("{}/record/{}", self.zone_url(zone), urlencode(id));
        let (status, text) = self.call("DELETE", &url, "").await?;
        if status == 404 || (200..300).contains(&status) {
            Ok(())
        } else {
            Err(format!("OVH returned HTTP {status}: {}", text.trim()))
        }
    }

    async fn refresh(&self, zone: &str) -> Result<(), String> {
        let url = format!("{}/refresh", self.zone_url(zone));
        let (status, text) = self.call("POST", &url, "").await?;
        if !(200..300).contains(&status) {
            return Err(format!("OVH returned HTTP {status}: {}", text.trim()));
        }
        Ok(())
    }
}

/// The OVH API base for a provider `endpoint` value.
pub fn ovh_base(endpoint: &str) -> Result<String, String> {
    ddns::drivers::ovh_base(endpoint)
}

// ---- Cloudflare ----------------------------------------------------------

pub struct CloudflareRecords {
    client: reqwest::Client,
    base: String,
    token: String,
}

impl CloudflareRecords {
    pub fn new(client: reqwest::Client, base: &str, token: &str) -> Self {
        Self {
            client,
            base: base.trim_end_matches('/').to_string(),
            token: token.to_string(),
        }
    }

    async fn decode(&self, resp: reqwest::Response) -> Result<serde_json::Value, String> {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!(
                "Cloudflare returned HTTP {}: {}",
                status.as_u16(),
                text.trim()
            ));
        }
        let envelope: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| format!("parsing the Cloudflare response: {e}"))?;
        if envelope.get("success").and_then(|s| s.as_bool()) != Some(true) {
            return Err(format!(
                "Cloudflare API error: {}",
                envelope
                    .get("errors")
                    .map(|e| e.to_string())
                    .unwrap_or_default()
            ));
        }
        Ok(envelope
            .get("result")
            .cloned()
            .unwrap_or(serde_json::Value::Null))
    }

    async fn zone_id(&self, zone: &str) -> Result<Option<String>, String> {
        let url = format!("{}/zones?name={}", self.base, urlencode(zone));
        let resp = self
            .client
            .get(&url)
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let result = self.decode(resp).await?;
        Ok(result
            .as_array()
            .and_then(|zones| zones.first())
            .and_then(|zone| zone.get("id"))
            .and_then(|id| id.as_str())
            .map(str::to_string))
    }

    async fn zone_id_or_err(&self, zone: &str) -> Result<String, String> {
        self.zone_id(zone)
            .await?
            .ok_or_else(|| format!("Cloudflare has no zone {zone:?}"))
    }
}

#[async_trait::async_trait]
impl RecordApi for CloudflareRecords {
    async fn zone_exists(&self, zone: &str) -> Result<bool, String> {
        Ok(self.zone_id(zone).await?.is_some())
    }

    async fn find(&self, zone: &str, fqdn: &str) -> Result<Vec<ZoneRecord>, String> {
        let zone_id = self.zone_id_or_err(zone).await?;
        let url = format!(
            "{}/zones/{}/dns_records?name={}",
            self.base,
            urlencode(&zone_id),
            urlencode(fqdn)
        );
        let resp = self
            .client
            .get(&url)
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let result = self.decode(resp).await?;
        Ok(result
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|record| {
                Some(ZoneRecord {
                    id: record.get("id")?.as_str()?.to_string(),
                    record_type: record
                        .get("type")
                        .and_then(|t| t.as_str())
                        .unwrap_or("")
                        .to_uppercase(),
                    target: record
                        .get("content")
                        .and_then(|c| c.as_str())
                        .unwrap_or("")
                        .to_string(),
                })
            })
            .collect())
    }

    async fn create_cname(&self, zone: &str, fqdn: &str, target: &str) -> Result<String, String> {
        let zone_id = self.zone_id_or_err(zone).await?;
        let url = format!("{}/zones/{}/dns_records", self.base, urlencode(&zone_id));
        let body = serde_json::json!({
            "type": "CNAME",
            "name": fqdn,
            "content": target.trim_end_matches('.'),
            "ttl": 1,
            "proxied": false,
        })
        .to_string();
        let resp = self
            .client
            .post(&url)
            .bearer_auth(&self.token)
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let result = self.decode(resp).await?;
        result
            .get("id")
            .and_then(|id| id.as_str())
            .map(str::to_string)
            .ok_or_else(|| "Cloudflare did not return a record id".to_string())
    }

    async fn update_cname(&self, zone: &str, id: &str, target: &str) -> Result<(), String> {
        let zone_id = self.zone_id_or_err(zone).await?;
        let url = format!(
            "{}/zones/{}/dns_records/{}",
            self.base,
            urlencode(&zone_id),
            urlencode(id)
        );
        let body = serde_json::json!({
            "content": target.trim_end_matches('.'),
            "ttl": 1,
            "proxied": false,
        })
        .to_string();
        let resp = self
            .client
            .patch(&url)
            .bearer_auth(&self.token)
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        self.decode(resp).await.map(|_| ())
    }

    async fn create_a(&self, zone: &str, fqdn: &str, ip: &str) -> Result<String, String> {
        let zone_id = self.zone_id_or_err(zone).await?;
        let url = format!("{}/zones/{}/dns_records", self.base, urlencode(&zone_id));
        let body = serde_json::json!({
            "type": "A",
            "name": fqdn,
            "content": ip.trim(),
            "ttl": 1,
            "proxied": false,
        })
        .to_string();
        let resp = self
            .client
            .post(&url)
            .bearer_auth(&self.token)
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let result = self.decode(resp).await?;
        result
            .get("id")
            .and_then(|id| id.as_str())
            .map(str::to_string)
            .ok_or_else(|| "Cloudflare did not return a record id".to_string())
    }

    async fn update_a(&self, zone: &str, id: &str, ip: &str) -> Result<(), String> {
        let zone_id = self.zone_id_or_err(zone).await?;
        let url = format!(
            "{}/zones/{}/dns_records/{}",
            self.base,
            urlencode(&zone_id),
            urlencode(id)
        );
        let body = serde_json::json!({
            "content": ip.trim(),
            "ttl": 1,
            "proxied": false,
        })
        .to_string();
        let resp = self
            .client
            .patch(&url)
            .bearer_auth(&self.token)
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        self.decode(resp).await.map(|_| ())
    }

    async fn delete(&self, zone: &str, id: &str) -> Result<(), String> {
        let zone_id = self.zone_id_or_err(zone).await?;
        let url = format!(
            "{}/zones/{}/dns_records/{}",
            self.base,
            urlencode(&zone_id),
            urlencode(id)
        );
        let resp = self
            .client
            .delete(&url)
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if resp.status().as_u16() == 404 {
            return Ok(());
        }
        self.decode(resp).await.map(|_| ())
    }

    async fn refresh(&self, _zone: &str) -> Result<(), String> {
        Ok(())
    }
}

/// Minimal RFC 3986 percent-encoding for query/path components.
fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// What to do with the records already present at the app's hostname.
#[derive(Debug, PartialEq, Eq)]
enum Action {
    /// Keep the matching record. `adopted` means the platform did not create
    /// it and must never delete it.
    Keep {
        id: String,
        adopted: bool,
    },
    Update(String),
    Create,
    Conflict(String),
}

fn plan_action(
    existing: &[ZoneRecord],
    owned_id: Option<&str>,
    owned_same_name: bool,
    target: &str,
    fqdn: &str,
) -> Action {
    let cname = existing
        .iter()
        .find(|record| record.record_type.eq_ignore_ascii_case("CNAME"));
    let other = existing
        .iter()
        .find(|record| !record.record_type.eq_ignore_ascii_case("CNAME"));
    match cname {
        Some(record) if normalize_target(&record.target) == normalize_target(target) => {
            // Adopt a matching pre-existing record unless this is the record
            // the platform itself created.
            Action::Keep {
                id: record.id.clone(),
                adopted: owned_id != Some(record.id.as_str()),
            }
        }
        Some(record) if owned_id == Some(record.id.as_str()) || owned_same_name => {
            Action::Update(record.id.clone())
        }
        Some(_) => Action::Conflict(format!("a different CNAME record already exists at {fqdn}")),
        None if other.is_some() => {
            Action::Conflict(format!("another DNS record already exists at {fqdn}"))
        }
        None => Action::Create,
    }
}

/// What to do with the records already present at the management hostname.
fn plan_a_action(
    existing: &[ZoneRecord],
    owned_id: Option<&str>,
    owned_same_name: bool,
    ip: &str,
    fqdn: &str,
) -> Action {
    if existing
        .iter()
        .any(|record| !record.record_type.eq_ignore_ascii_case("A"))
    {
        return Action::Conflict(format!("another DNS record already exists at {fqdn}"));
    }
    if let Some(record) = existing.iter().find(|record| {
        record.record_type.eq_ignore_ascii_case("A")
            && normalize_target(&record.target) == normalize_target(ip)
    }) {
        return Action::Keep {
            id: record.id.clone(),
            adopted: owned_id != Some(record.id.as_str()),
        };
    }
    if let Some(owned_id) = owned_id {
        if let Some(record) = existing.iter().find(|record| record.id == owned_id) {
            return Action::Update(record.id.clone());
        }
    }
    if let Some(record) = existing
        .iter()
        .find(|record| record.record_type.eq_ignore_ascii_case("A"))
    {
        if owned_same_name {
            return Action::Update(record.id.clone());
        }
        return Action::Conflict(format!("a different A record already exists at {fqdn}"));
    }
    Action::Create
}

/// The CNAME/A reconciler shared with the app manager and remote access.
pub struct DnsService {
    client: reqwest::Client,
    kube: Option<Arc<kube::Client>>,
    apps_namespace: String,
    domains: Arc<crate::certs::Store>,
    ddns: Option<Arc<ddns::Store>>,
    ovh_base: Option<String>,
    cloudflare_base: Option<String>,
    zones: Mutex<HashMap<String, String>>,
    /// Shared live remote-access state for Private exposure (FR-NB-14).
    remote_exposure: Option<Arc<std::sync::RwLock<crate::apps::RemoteExposure>>>,
    /// Test seam: bypass the provider HTTP/Kubernetes client.
    #[cfg(test)]
    test_api: Option<Arc<dyn RecordApi>>,
}

impl DnsService {
    pub fn new(
        kube: Option<Arc<kube::Client>>,
        apps_namespace: &str,
        domains: Arc<crate::certs::Store>,
        ddns: Option<Arc<ddns::Store>>,
    ) -> Self {
        Self {
            client: ddns::default_client(),
            kube,
            apps_namespace: apps_namespace.to_string(),
            domains,
            ddns,
            ovh_base: None,
            cloudflare_base: None,
            zones: Mutex::new(HashMap::new()),
            remote_exposure: None,
            #[cfg(test)]
            test_api: None,
        }
    }

    /// Override the provider API bases (tests).
    pub fn with_endpoints(mut self, ovh: Option<String>, cloudflare: Option<String>) -> Self {
        self.ovh_base = ovh;
        self.cloudflare_base = cloudflare;
        self
    }

    /// Share the live remote-access snapshot used for Private exposure
    /// (FR-NB-14).
    pub fn with_remote_exposure(
        mut self,
        shared: Arc<std::sync::RwLock<crate::apps::RemoteExposure>>,
    ) -> Self {
        self.remote_exposure = Some(shared);
        self
    }

    fn remote_exposure_snapshot(&self) -> crate::apps::RemoteExposure {
        self.remote_exposure
            .as_ref()
            .and_then(|shared| shared.read().ok().map(|guard| guard.clone()))
            .unwrap_or_default()
    }

    #[cfg(test)]
    fn with_test_api(mut self, api: Arc<dyn RecordApi>) -> Self {
        self.test_api = Some(api);
        self
    }

    /// Whether a persisted record target is an IPv4 address (an A record)
    /// rather than a CNAME hostname.
    fn target_is_ipv4(target: &str) -> bool {
        target.trim().parse::<std::net::Ipv4Addr>().is_ok()
    }

    /// Build the provider client from the domain's cert-manager Secret.
    async fn api_for(&self, domain: &Domain) -> Result<Box<dyn RecordApi>, String> {
        #[cfg(test)]
        if let Some(api) = &self.test_api {
            return Ok(Box::new(api.clone()));
        }
        if !provider_supported(&domain.dns_provider) {
            return Err(format!(
                "provider {:?} cannot create app DNS records",
                domain.dns_provider
            ));
        }
        let Some(kube) = &self.kube else {
            return Err("no Kubernetes client is available to read DNS credentials".to_string());
        };
        if domain.credentials_secret.is_empty() {
            return Err("the domain has no credentials Secret".to_string());
        }
        let secret = kube
            .get_json("secret", &domain.credentials_secret, &self.apps_namespace)
            .await?
            .ok_or_else(|| {
                format!(
                    "reading Secret {}/{}: not found",
                    self.apps_namespace, domain.credentials_secret
                )
            })?;
        let data = secret
            .get("data")
            .and_then(|data| data.as_object())
            .cloned()
            .unwrap_or_default();
        let value = |key: &str| -> String {
            data.get(key)
                .and_then(|v| v.as_str())
                .and_then(|encoded| {
                    use base64::Engine;
                    base64::engine::general_purpose::STANDARD
                        .decode(encoded)
                        .ok()
                })
                .map(|raw| String::from_utf8_lossy(&raw).trim().to_string())
                .unwrap_or_default()
        };
        match domain.dns_provider.as_str() {
            "ovh" => {
                let endpoint = domain
                    .provider_config
                    .get("endpoint")
                    .map(String::as_str)
                    .unwrap_or("");
                let base = match &self.ovh_base {
                    Some(base) => base.clone(),
                    None => ovh_base(endpoint)?,
                };
                let application_key = value("applicationKey");
                let application_secret = value("applicationSecret");
                let consumer_key = value("consumerKey");
                if application_key.is_empty()
                    || application_secret.is_empty()
                    || consumer_key.is_empty()
                {
                    return Err(
                        "OVH app records need applicationKey, applicationSecret and consumerKey"
                            .to_string(),
                    );
                }
                Ok(Box::new(OvhRecords::new(
                    self.client.clone(),
                    &base,
                    &application_key,
                    &application_secret,
                    &consumer_key,
                )))
            }
            "cloudflare" => {
                let token = value("api-token");
                if token.is_empty() {
                    return Err("Cloudflare app records need an api-token".to_string());
                }
                Ok(Box::new(CloudflareRecords::new(
                    self.client.clone(),
                    self.cloudflare_base
                        .as_deref()
                        .unwrap_or("https://api.cloudflare.com/client/v4"),
                    &token,
                )))
            }
            other => Err(format!("provider {other:?} cannot create app DNS records")),
        }
    }

    /// Walk the base domain upward until the provider recognises a zone.
    async fn zone_for(&self, api: &dyn RecordApi, base_domain: &str) -> Result<String, String> {
        if let Some(zone) = self.zones.lock().unwrap().get(base_domain) {
            return Ok(zone.clone());
        }
        let labels: Vec<&str> = base_domain.split('.').collect();
        for start in 0..labels.len() {
            let candidate = labels[start..].join(".");
            if candidate.is_empty() {
                continue;
            }
            if api.zone_exists(&candidate).await? {
                self.zones
                    .lock()
                    .unwrap()
                    .insert(base_domain.to_string(), candidate.clone());
                return Ok(candidate);
            }
        }
        Err(format!(
            "no DNS zone managed by the provider contains {base_domain}"
        ))
    }

    fn error_state(
        previous: Option<&DnsState>,
        fqdn: &str,
        target: &str,
        provider: &str,
        base_domain: &str,
        error: String,
    ) -> DnsState {
        // Never overwrite the identity of an existing record state when a
        // reconcile fails: the old provider/zone/record id/owned flag must stay
        // usable for cleanup and retries (review finding 4).
        let mut state = match previous {
            Some(previous) => previous.clone(),
            None => DnsState {
                fqdn: fqdn.to_string(),
                target: target.to_string(),
                provider: provider.to_string(),
                base_domain: base_domain.to_string(),
                ..Default::default()
            },
        };
        state.status = "error".to_string();
        state.error = error;
        state.updated_at = Some(chrono::Utc::now());
        state
    }

    /// Build the provider identity captured with the record. When present it
    /// is authoritative even if the domain record has since changed provider,
    /// credentials Secret or provider config (review finding 1b).
    fn identity_domain(state: &DnsState) -> Option<Domain> {
        if state.provider.is_empty() || state.credentials_secret.is_empty() {
            return None;
        }
        Some(Domain {
            base_domain: state.base_domain.clone(),
            dns_provider: state.provider.clone(),
            credentials_secret: state.credentials_secret.clone(),
            provider_config: state.provider_config.clone(),
            ..Default::default()
        })
    }

    async fn api_for_state(&self, state: &DnsState) -> Result<Box<dyn RecordApi>, String> {
        let base = if state.base_domain.is_empty() {
            return Err("the DNS state has no base domain".to_string());
        } else {
            state.base_domain.clone()
        };
        if let Some(identity) = Self::identity_domain(state) {
            self.api_for(&identity).await
        } else {
            let domain = self.domains.get(&base)?;
            if !state.provider.is_empty() && state.provider != domain.dns_provider {
                return Err(format!(
                    "provider mismatch: refusing to talk to record {} with provider {:?}: the domain now uses {:?}",
                    state.record_id, state.provider, domain.dns_provider
                ));
            }
            self.api_for(&domain).await
        }
    }

    async fn retry_refresh_only(&self, state: &mut DnsState) -> Result<(), String> {
        if !state.refresh_pending {
            return Ok(());
        }
        let api = self.api_for_state(state).await?;
        match api.refresh(&state.zone).await {
            Ok(()) => {
                state.refresh_pending = false;
                state.status = "ok".to_string();
                state.error.clear();
                state.updated_at = Some(chrono::Utc::now());
                Ok(())
            }
            Err(e) => {
                state.status = "error".to_string();
                state.error = e.clone();
                state.updated_at = Some(chrono::Utc::now());
                Err(e)
            }
        }
    }

    async fn delete_state(&self, state: &DnsState) -> Result<(), String> {
        if !state.owned || state.record_id.is_empty() {
            return Ok(());
        }
        let api = self.api_for_state(state).await?;
        api.delete(&state.zone, &state.record_id).await?;
        if let Err(e) = api.refresh(&state.zone).await {
            return Err(format!("{RECORD_DELETED_REFRESH_PREFIX}{e}"));
        }
        Ok(())
    }
}

/// Marker used internally when the provider delete succeeded but the zone
/// refresh failed: the owned record is gone even though the call returned Err.
pub(crate) const RECORD_DELETED_REFRESH_PREFIX: &str = "record deleted; zone refresh failed: ";

impl DnsService {
    /// No record is desired (Local, or Private while remote access is off):
    /// delete the owned live record and retry any queued owned cleanup. Adopted
    /// records are never deleted.
    async fn reconcile_no_record(&self, previous: Option<&DnsState>) -> Option<DnsState> {
        let previous = previous?;
        if !previous.owned && previous.pending_cleanup.is_none() && !previous.refresh_pending {
            return None;
        }
        let mut state = previous.clone();
        match self.delete_management_record(&mut state).await {
            Ok(()) => None,
            Err(e) => {
                state.status = "error".to_string();
                state.error = e;
                state.updated_at = Some(chrono::Utc::now());
                Some(state)
            }
        }
    }

    /// Retry queued owned cleanup entries; failures stay queued in the new
    /// state's `pendingCleanup` chain.
    async fn retry_pending_cleanup(
        &self,
        pending: Vec<DnsState>,
        live: Option<&DnsState>,
    ) -> Vec<DnsState> {
        let mut remaining = Vec::new();
        let mut seen: Vec<DnsState> = Vec::new();
        for entry in pending {
            if !entry.owned || entry.record_id.is_empty() {
                continue;
            }
            if seen.iter().any(|prior| prior.same_record_identity(&entry)) {
                continue;
            }
            seen.push(entry.clone());
            if let Some(live) = live {
                if live.same_record_identity(&entry) {
                    continue;
                }
            }
            if let Err(e) = self.delete_state(&entry).await {
                tracing::warn!(
                    "could not remove the previous app DNS record {}: {e}",
                    entry.fqdn
                );
                remaining.push(entry);
            }
        }
        remaining
    }

    /// Private (`FR-NB-14`): publish only `<subdomain>.<managed-domain>` as an
    /// A record to the NetBird IP, and only while remote access is enabled and
    /// connected with a managed domain. NEVER creates or updates a CNAME.
    async fn reconcile_private(
        &self,
        rec: &Record,
        previous: Option<&DnsState>,
    ) -> Option<DnsState> {
        let ctx = self.remote_exposure_snapshot();
        if !ctx.known {
            // Startup before the first remote-access observation: keep the
            // persisted record untouched instead of deleting it.
            return previous.cloned();
        }
        let subdomain = rec.exposure.subdomain.trim();
        let managed = ctx
            .managed_domain
            .as_deref()
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|value| !value.is_empty());
        let netbird_ip = if ctx.connected {
            ctx.netbird_ip
                .as_deref()
                .and_then(|value| value.trim().parse::<std::net::Ipv4Addr>().ok())
                .map(|ip| ip.to_string())
        } else {
            None
        };
        let (Some(domain_base), Some(ip)) = (managed, netbird_ip) else {
            return self.reconcile_no_record(previous).await;
        };
        if subdomain.is_empty() {
            return self.reconcile_no_record(previous).await;
        }
        let fqdn = format!("{subdomain}.{domain_base}");
        let domain = match self.domains.get(&domain_base) {
            Ok(domain) => domain,
            Err(e) => return Some(Self::error_state(previous, &fqdn, &ip, "", &domain_base, e)),
        };
        if !provider_supported(&domain.dns_provider) {
            return Some(Self::error_state(
                previous,
                &fqdn,
                &ip,
                &domain.dns_provider,
                &domain_base,
                format!(
                    "provider {:?} cannot create Private app DNS records; use ovh or cloudflare",
                    domain.dns_provider
                ),
            ));
        }
        let api = match self.api_for(&domain).await {
            Ok(api) => api,
            Err(e) => {
                return Some(Self::error_state(
                    previous,
                    &fqdn,
                    &ip,
                    &domain.dns_provider,
                    &domain_base,
                    e,
                ))
            }
        };
        let mut pending: Vec<DnsState> = Vec::new();
        let mut pre_handled = false;
        if let Some(prev) = previous {
            pending.extend(prev.pending_cleanup_list());
            let prev_is_a = prev.target.is_empty() || Self::target_is_ipv4(&prev.target);
            let compatible = prev_is_a
                && prev.fqdn.eq_ignore_ascii_case(&fqdn)
                && prev.base_domain.eq_ignore_ascii_case(&domain_base)
                && prev.provider == domain.dns_provider;
            if !compatible
                && prev.owned
                && !prev.record_id.is_empty()
                && prev.fqdn.eq_ignore_ascii_case(&fqdn)
            {
                // Only a same-name type/provider change must be deleted before
                // the new record is planned; a rename or managed-domain move
                // keeps the old record until the new one exists (FR-DNS-09).
                let old = prev.without_pending_cleanup();
                match self.delete_state(&old).await {
                    Ok(()) => {
                        pre_handled = true;
                    }
                    Err(e) => {
                        // Preserve the previous identity AND any queued
                        // pendingCleanup chain so earlier failed deletes are
                        // not lost.
                        let mut failed = prev.clone();
                        failed.status = "error".to_string();
                        failed.error = e;
                        failed.updated_at = Some(chrono::Utc::now());
                        return Some(failed);
                    }
                }
            }
        }
        let previous_for_plan = if pre_handled { None } else { previous };
        let mut state = self
            .reconcile_host_with_api(api.as_ref(), &domain, &fqdn, &ip, previous_for_plan)
            .await;
        if !pre_handled {
            if let Some(prev) = previous {
                if prev.owned && !prev.record_id.is_empty() && !prev.same_record_identity(&state) {
                    // Even when the new record's zone refresh failed, the new
                    // identity exists; queue the old owned record so a failed
                    // refresh cannot leak it.
                    let old = prev.without_pending_cleanup();
                    if !pending.iter().any(|entry| entry.same_record_identity(&old)) {
                        pending.push(old);
                    }
                }
            }
        }
        let remaining = self.retry_pending_cleanup(pending, Some(&state)).await;
        state = state.with_pending_cleanup(remaining);
        Some(state)
    }

    /// Retry pending cleanup entries and refresh-pending states without
    /// touching a live record.
    async fn retry_owned_cleanup(&self, state: &DnsState) -> (Option<DnsState>, Option<String>) {
        let mut next = state.clone();
        let mut errors = Vec::new();
        let mut retried = false;
        if next.refresh_pending {
            retried = true;
            if let Err(e) = self.retry_refresh_only(&mut next).await {
                errors.push(e);
            }
        }
        let mut remaining = Vec::new();
        for mut entry in state.pending_cleanup_list() {
            if entry.refresh_pending && !(entry.owned && !entry.record_id.is_empty()) {
                retried = true;
                if let Err(e) = self.retry_refresh_only(&mut entry).await {
                    errors.push(format!("{}: {e}", entry.fqdn));
                    remaining.push(entry);
                }
                continue;
            }
            if !entry.owned || entry.record_id.is_empty() {
                continue;
            }
            retried = true;
            let original = entry.clone();
            match self.delete_state(&entry).await {
                Ok(()) => {}
                Err(e) if e.starts_with(RECORD_DELETED_REFRESH_PREFIX) => {
                    entry.owned = false;
                    entry.record_id.clear();
                    entry.refresh_pending = true;
                    if let Err(re) = self.retry_refresh_only(&mut entry).await {
                        errors.push(format!("{}: {re}", entry.fqdn));
                        // Keep the saved identity so every reconcile path
                        // re-attempts the idempotent delete before refresh.
                        remaining.push(original);
                    }
                }
                Err(e) => {
                    errors.push(format!("{}: {e}", entry.fqdn));
                    remaining.push(original);
                }
            }
        }
        next = next.with_pending_cleanup(remaining);
        let live = !next.record_id.is_empty();
        let keep = live || next.pending_cleanup.is_some() || next.refresh_pending;
        let mut result = keep.then_some(next);
        if !errors.is_empty() {
            let message = errors.join("; ");
            if let Some(state) = result.as_mut() {
                state.status = "error".to_string();
                state.error = message.clone();
                state.updated_at = Some(chrono::Utc::now());
            }
            return (result, Some(message));
        }
        if retried {
            if let Some(state) = result.as_mut() {
                state.status = "ok".to_string();
                state.error.clear();
                state.updated_at = Some(chrono::Utc::now());
            }
        }
        (result, None)
    }

    /// Remove only owned records whose saved domain matches `base_domain`.
    /// A live record on another domain (and its identity) is preserved, while
    /// matching pending cleanup entries are deleted even if the live record is
    /// on another domain. A legacy state with an empty base falls back to the
    /// app base domain.
    async fn remove_owned_records_for_domain(
        &self,
        state: &DnsState,
        base_domain: &str,
        app_base_domain: &str,
    ) -> (Option<DnsState>, Option<String>) {
        let app_base = app_base_domain.trim();
        let live_base = if state.base_domain.trim().is_empty() {
            app_base
        } else {
            state.base_domain.trim()
        };
        let live_matches = live_base.eq_ignore_ascii_case(base_domain);
        let mut next = state.clone();
        if next.base_domain.trim().is_empty() && !live_base.is_empty() {
            next.base_domain = live_base.to_string();
        }
        let mut errors = Vec::new();
        if live_matches && next.refresh_pending && !(next.owned && !next.record_id.is_empty()) {
            if let Err(e) = self.retry_refresh_only(&mut next).await {
                errors.push(e);
            }
        }
        if live_matches && next.owned && !next.record_id.is_empty() {
            match self.delete_state(&next).await {
                Ok(()) => {
                    next.owned = false;
                    next.record_id.clear();
                    next.refresh_pending = false;
                }
                Err(e) => {
                    if e.starts_with(RECORD_DELETED_REFRESH_PREFIX) {
                        next.owned = false;
                        next.record_id.clear();
                        next.refresh_pending = true;
                    }
                    errors.push(e);
                }
            }
        }
        let mut remaining = Vec::new();
        for pending in state.pending_cleanup_list() {
            let pending_base = if pending.base_domain.trim().is_empty() {
                app_base
            } else {
                pending.base_domain.trim()
            };
            if !pending_base.eq_ignore_ascii_case(base_domain) {
                remaining.push(pending);
                continue;
            }
            if pending.refresh_pending && !(pending.owned && !pending.record_id.is_empty()) {
                let mut entry = pending;
                if let Err(e) = self.retry_refresh_only(&mut entry).await {
                    errors.push(format!("{}: {e}", entry.fqdn));
                    remaining.push(entry);
                }
                continue;
            }
            if !pending.owned || pending.record_id.is_empty() {
                continue;
            }
            if live_matches && state.owned && state.same_record_identity(&pending) {
                continue;
            }
            let mut pending_for_delete = pending.clone();
            if pending_for_delete.base_domain.trim().is_empty() && !app_base.is_empty() {
                pending_for_delete.base_domain = app_base.to_string();
            }
            if let Err(e) = self.delete_state(&pending_for_delete).await {
                errors.push(format!("{}: {e}", pending.fqdn));
                remaining.push(pending);
            }
        }
        next = next.with_pending_cleanup(remaining);
        let keep =
            !next.record_id.is_empty() || next.pending_cleanup.is_some() || next.refresh_pending;
        let mut result = keep.then_some(next);
        if !errors.is_empty() {
            let message = errors.join("; ");
            if let Some(state) = result.as_mut() {
                state.status = "error".to_string();
                state.error = message.clone();
                state.updated_at = Some(chrono::Utc::now());
            }
            return (result, Some(message));
        }
        (result, None)
    }

    /// Public: the existing FR-DNS-09 CNAME to the domain's DDNS target, with
    /// cleanup of any owned record left by a level/domain/provider move.
    async fn reconcile_public(&self, rec: &Record, base: &str) -> Option<DnsState> {
        let previous = rec.dns.as_ref();
        let base = base.trim();
        let subdomain = rec.exposure.subdomain.trim();
        let desired_fqdn = if subdomain.is_empty() || base.is_empty() {
            String::new()
        } else {
            format!("{subdomain}.{base}")
        };
        self.reconcile_public_host(&desired_fqdn, base, previous)
            .await
    }

    /// FR-DNS-09 CNAME reconcile for an arbitrary public host (used by app
    /// exposure and by the public `share.<domain>` route, FR-LINK-02).
    async fn reconcile_public_host(
        &self,
        desired_fqdn: &str,
        base: &str,
        previous: Option<&DnsState>,
    ) -> Option<DnsState> {
        if desired_fqdn.is_empty() || base.is_empty() {
            return self.reconcile_no_record(previous).await;
        }
        let desired_fqdn = desired_fqdn.to_string();
        let base = base.to_string();

        let domain = match self.domains.get(&base) {
            Ok(domain) => domain,
            Err(_) => return self.reconcile_no_record(previous).await,
        };
        let entry_id = domain
            .app_records_ddns_entry
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty());
        let Some(entry_id) = entry_id else {
            return self.reconcile_no_record(previous).await;
        };
        let entry = match self.ddns.as_ref().map(|store| store.get(entry_id)) {
            Some(Ok(entry)) => entry,
            Some(Err(e)) => {
                return Some(Self::error_state(
                    previous,
                    &desired_fqdn,
                    "",
                    &domain.dns_provider,
                    &base,
                    e,
                ))
            }
            None => {
                return Some(Self::error_state(
                    previous,
                    &desired_fqdn,
                    "",
                    &domain.dns_provider,
                    &base,
                    "dynamic DNS is not enabled".to_string(),
                ))
            }
        };
        let target = ddns::fqdn(&entry.zone, &entry.record);
        if target.is_empty() {
            return Some(Self::error_state(
                previous,
                &desired_fqdn,
                "",
                &domain.dns_provider,
                &base,
                format!("DDNS entry {entry_id:?} has no target host"),
            ));
        }
        if normalize_target(&target) == normalize_target(&desired_fqdn) {
            return Some(Self::error_state(
                previous,
                &desired_fqdn,
                &target,
                &domain.dns_provider,
                &base,
                "the app hostname would point at itself".to_string(),
            ));
        }

        let api = match self.api_for(&domain).await {
            Ok(api) => api,
            Err(e) => {
                return Some(Self::error_state(
                    previous,
                    &desired_fqdn,
                    &target,
                    &domain.dns_provider,
                    &base,
                    e,
                ))
            }
        };
        let zone = match self.zone_for(api.as_ref(), &base).await {
            Ok(zone) => zone,
            Err(e) => {
                return Some(Self::error_state(
                    previous,
                    &desired_fqdn,
                    &target,
                    &domain.dns_provider,
                    &base,
                    e,
                ))
            }
        };

        // A previous owned record of another type (for example a Private A
        // record) at this same name must be deleted before planning the CNAME,
        // otherwise it would be seen as a conflicting foreign record.
        let mut pre_deleted_previous = false;
        if let Some(prev) = previous {
            if prev.owned && !prev.record_id.is_empty() {
                let prev_is_cname = prev.target.is_empty() || !Self::target_is_ipv4(&prev.target);
                let compatible = prev_is_cname
                    && prev.fqdn.eq_ignore_ascii_case(&desired_fqdn)
                    && prev.base_domain.eq_ignore_ascii_case(&base)
                    && prev.provider == domain.dns_provider;
                if !compatible && prev.fqdn.eq_ignore_ascii_case(&desired_fqdn) {
                    let old = prev.without_pending_cleanup();
                    if let Err(e) = self.delete_state(&old).await {
                        return Some(Self::error_state(
                            Some(prev),
                            &desired_fqdn,
                            &target,
                            &domain.dns_provider,
                            &base,
                            e,
                        ));
                    }
                    pre_deleted_previous = true;
                }
            }
        }

        let existing = match api.find(&zone, &desired_fqdn).await {
            Ok(records) => records,
            Err(e) => {
                return Some(Self::error_state(
                    previous,
                    &desired_fqdn,
                    &target,
                    &domain.dns_provider,
                    &base,
                    e,
                ))
            }
        };
        let owned = if pre_deleted_previous {
            None
        } else {
            previous.filter(|state| {
                state.owned
                    && state.fqdn.eq_ignore_ascii_case(&desired_fqdn)
                    && state.base_domain.eq_ignore_ascii_case(&base)
                    && state.provider == domain.dns_provider
                    && state.zone.eq_ignore_ascii_case(&zone)
            })
        };
        let owned_id = owned
            .map(|state| state.record_id.clone())
            .filter(|id| !id.is_empty());
        let owned_same_name = owned.is_some();

        let write_error = |error: String| {
            Self::error_state(
                previous,
                &desired_fqdn,
                &target,
                &domain.dns_provider,
                &base,
                error,
            )
        };

        let action = plan_action(
            &existing,
            owned_id.as_deref(),
            owned_same_name,
            &target,
            &desired_fqdn,
        );
        let (record_id, changed, owned) = match action {
            Action::Keep { id, adopted } => (id, false, !adopted),
            Action::Update(id) => {
                if let Err(e) = api.update_cname(&zone, &id, &target).await {
                    return Some(write_error(e));
                }
                (id, true, true)
            }
            Action::Conflict(error) => return Some(write_error(error)),
            Action::Create => match api.create_cname(&zone, &desired_fqdn, &target).await {
                Ok(id) => (id, true, true),
                Err(e) => return Some(write_error(e)),
            },
        };

        let pending_refresh = previous.is_some_and(|prev| {
            prev.refresh_pending
                && owned
                && !prev.record_id.is_empty()
                && prev.record_id == record_id
                && prev.fqdn.eq_ignore_ascii_case(&desired_fqdn)
                && prev.base_domain.eq_ignore_ascii_case(&base)
                && prev.provider == domain.dns_provider
                && prev.zone.eq_ignore_ascii_case(&zone)
        });
        let mut refresh_error: Option<String> = None;
        if changed || pending_refresh {
            if let Err(e) = api.refresh(&zone).await {
                // Keep the newly created/updated identity even when the zone
                // refresh fails (retried via refresh_pending) so the next pass
                // does not treat the new record as foreign.
                refresh_error = Some(e);
            }
        }

        let mut state = DnsState {
            fqdn: desired_fqdn,
            target,
            provider: domain.dns_provider.clone(),
            zone,
            record_id,
            owned,
            status: if refresh_error.is_some() {
                "error".to_string()
            } else {
                "ok".to_string()
            },
            error: refresh_error.clone().unwrap_or_default(),
            updated_at: Some(chrono::Utc::now()),
            base_domain: base,
            credentials_secret: domain.credentials_secret.clone(),
            provider_config: crate::server::config_export::safe_provider_config_values(
                &domain.provider_config,
            ),
            refresh_pending: refresh_error.is_some(),
            pending_cleanup: None,
        };

        // Clean up any previous owned record (rename, domain/provider move or
        // a level switch). A failed cleanup does not fail the new state: it is
        // queued in `pendingCleanup` and retried by later reconciles.
        let mut pending: Vec<DnsState> = Vec::new();
        if let Some(prev) = previous {
            pending.extend(prev.pending_cleanup_list());
            if prev.owned
                && !prev.record_id.is_empty()
                && !pre_deleted_previous
                && !prev.same_record_identity(&state)
            {
                let old = prev.without_pending_cleanup();
                if !pending.iter().any(|entry| entry.same_record_identity(&old)) {
                    pending.push(old);
                }
            }
        }
        let remaining = self.retry_pending_cleanup(pending, Some(&state)).await;
        state = state.with_pending_cleanup(remaining);
        Some(state)
    }
}

#[async_trait::async_trait]
impl AppDns for DnsService {
    async fn reconcile(&self, rec: &Record, base_domain: &str) -> Option<DnsState> {
        let base = if rec.base_domain.is_empty() {
            base_domain.to_string()
        } else {
            rec.base_domain.clone()
        };
        match rec.exposure.effective_level() {
            crate::apps::ExposureLevel::Local => self.reconcile_no_record(rec.dns.as_ref()).await,
            crate::apps::ExposureLevel::Private => {
                self.reconcile_private(rec, rec.dns.as_ref()).await
            }
            crate::apps::ExposureLevel::Public => self.reconcile_public(rec, &base).await,
        }
    }

    async fn remove(&self, rec: &Record) -> Result<(), String> {
        let Some(state) = &rec.dns else {
            return Ok(());
        };
        let mut state = state.clone();
        self.delete_management_record(&mut state).await
    }

    async fn remove_domain(
        &self,
        rec: &Record,
        base_domain: &str,
        app_base_domain: &str,
    ) -> (Option<DnsState>, Option<String>) {
        let Some(state) = &rec.dns else {
            return (None, None);
        };
        self.remove_owned_records_for_domain(state, base_domain, app_base_domain)
            .await
    }

    async fn clear_owned(&self, rec: &Record) -> (Option<DnsState>, Option<String>) {
        let Some(state) = &rec.dns else {
            return (None, None);
        };
        let mut next = state.clone();
        let result = self.delete_management_record(&mut next).await;
        let live_present = next.owned && !next.record_id.is_empty();
        let keep = live_present || next.pending_cleanup.is_some() || next.refresh_pending;
        match result {
            Ok(()) => (keep.then_some(next), None),
            Err(e) => {
                next.status = "error".to_string();
                next.error = e.clone();
                next.updated_at = Some(chrono::Utc::now());
                (Some(next), Some(e))
            }
        }
    }

    async fn retry_cleanup(&self, rec: &Record) -> (Option<DnsState>, Option<String>) {
        let Some(state) = &rec.dns else {
            return (None, None);
        };
        self.retry_owned_cleanup(state).await
    }
}

/// The management DNS provider operations used by NetBird remote access.
#[async_trait::async_trait]
pub trait ManagementDns: Send + Sync {
    /// Create, adopt, update or report an error for the `nas.<domain>` A record.
    async fn reconcile_management_record(
        &self,
        base_domain: &str,
        fqdn: &str,
        ip: &str,
        previous: Option<&DnsState>,
    ) -> DnsState;
    /// Delete an owned management record (no-op for an adopted/missing one).
    /// Pending cleanup entries that succeed are dropped from `state`; failed
    /// entries remain queued.
    async fn delete_management_record(&self, state: &mut DnsState) -> Result<(), String>;
    /// Reconcile a public CNAME that follows the domain's public app records
    /// (its `appRecordsDdnsEntry` target), with the same FR-DNS-09 ownership
    /// and conflict rules. Used for `share.<domain>` (FR-LINK-02).
    async fn reconcile_public_cname(
        &self,
        base_domain: &str,
        fqdn: &str,
        previous: Option<&DnsState>,
    ) -> Option<DnsState>;
    /// Delete an owned public CNAME; adopted/foreign records are untouched.
    async fn delete_public_cname(&self, state: &mut DnsState) -> Result<(), String>;
}

impl DnsService {
    async fn reconcile_host_with_api(
        &self,
        api: &dyn RecordApi,
        domain: &Domain,
        fqdn: &str,
        ip: &str,
        previous: Option<&DnsState>,
    ) -> DnsState {
        let base = domain.base_domain.clone();
        let provider = domain.dns_provider.clone();
        let fail = |error: String| Self::error_state(previous, fqdn, ip, &provider, &base, error);
        if fqdn.trim().is_empty() {
            return fail("the management hostname is empty".to_string());
        }
        if ip.trim().parse::<std::net::Ipv4Addr>().is_err() {
            return fail(format!("{ip:?} is not an IPv4 address for an A record"));
        }
        let ip = ip.trim().to_string();
        let zone = match self.zone_for(api, &base).await {
            Ok(zone) => zone,
            Err(e) => return fail(e),
        };
        let existing = match api.find(&zone, fqdn).await {
            Ok(records) => records,
            Err(e) => return fail(e),
        };
        // Record ids can repeat across zones (OVH uses per-zone numbers); only
        // claim ownership of an id when the previous identity is the same
        // fqdn/zone/provider. Otherwise it is kept solely for error-state
        // preservation and a foreign record with the same id is never updated.
        let owned = previous.filter(|state| {
            state.owned
                && state.fqdn.eq_ignore_ascii_case(fqdn)
                && state.zone.eq_ignore_ascii_case(&zone)
                && state.provider == provider
        });
        let owned_id = owned
            .map(|state| state.record_id.clone())
            .filter(|id| !id.is_empty());
        let owned_same_name = owned.is_some();
        let (record_id, changed, owned) =
            match plan_a_action(&existing, owned_id.as_deref(), owned_same_name, &ip, fqdn) {
                Action::Keep { id, adopted } => (id, false, !adopted),
                Action::Update(id) => {
                    if let Err(e) = api.update_a(&zone, &id, &ip).await {
                        return fail(e);
                    }
                    (id, true, true)
                }
                Action::Conflict(error) => return fail(error),
                Action::Create => match api.create_a(&zone, fqdn, &ip).await {
                    Ok(id) => (id, true, true),
                    Err(e) => return fail(e),
                },
            };
        let pending_refresh = previous.is_some_and(|prev| {
            prev.refresh_pending
                && prev.owned
                && !prev.record_id.is_empty()
                && prev.record_id == record_id
                && prev.fqdn.eq_ignore_ascii_case(fqdn)
                && prev.base_domain.eq_ignore_ascii_case(&base)
                && prev.provider == provider
                && prev.zone.eq_ignore_ascii_case(&zone)
        });
        let mut state = DnsState {
            fqdn: fqdn.to_string(),
            target: ip,
            provider: domain.dns_provider.clone(),
            zone,
            record_id,
            owned,
            status: "ok".to_string(),
            error: String::new(),
            updated_at: Some(chrono::Utc::now()),
            base_domain: base,
            credentials_secret: domain.credentials_secret.clone(),
            provider_config: crate::server::config_export::safe_provider_config_values(
                &domain.provider_config,
            ),
            refresh_pending: false,
            pending_cleanup: None,
        };
        if changed || pending_refresh {
            if let Err(e) = api.refresh(&state.zone).await {
                // The create/update already happened (or a previous refresh is
                // still pending): keep the new record's identity/ownership and
                // the pending flag so the next reconcile retries refresh
                // instead of flipping to ok (pass-3 findings 1/2).
                state.status = "error".to_string();
                state.error = e;
                state.refresh_pending = true;
                state.updated_at = Some(chrono::Utc::now());
                return state;
            }
        }
        state
    }
}

#[async_trait::async_trait]
impl ManagementDns for DnsService {
    async fn reconcile_management_record(
        &self,
        base_domain: &str,
        fqdn: &str,
        ip: &str,
        previous: Option<&DnsState>,
    ) -> DnsState {
        let provider = previous.map(|p| p.provider.clone()).unwrap_or_default();
        let domain = match self.domains.get(base_domain) {
            Ok(domain) => domain,
            Err(e) => return Self::error_state(previous, fqdn, ip, &provider, base_domain, e),
        };
        if !provider_supported(&domain.dns_provider) {
            return Self::error_state(
                previous,
                fqdn,
                ip,
                &domain.dns_provider,
                base_domain,
                format!(
                    "provider {:?} cannot create management DNS records; use ovh or cloudflare",
                    domain.dns_provider
                ),
            );
        }
        let api = match self.api_for(&domain).await {
            Ok(api) => api,
            Err(e) => {
                return Self::error_state(previous, fqdn, ip, &domain.dns_provider, base_domain, e)
            }
        };
        let state = self
            .reconcile_host_with_api(api.as_ref(), &domain, fqdn, ip, previous)
            .await;
        // Preserve the new record's identity/ownership even when removing the
        // previous owned record fails: carry that previous identity as pending
        // cleanup and retry it on the next reconcile.
        let mut pending = previous
            .map(DnsState::pending_cleanup_list)
            .unwrap_or_default();
        if !state.record_id.is_empty() {
            // A later reconcile may have selected the pending record again;
            // never delete the record that is now live state.
            pending.retain(|entry| !entry.same_record_identity(&state));
        }
        if !state.record_id.is_empty() {
            if let Some(prev) = previous {
                if prev.owned && !prev.record_id.is_empty() && !prev.same_record_identity(&state) {
                    let candidate = prev.without_pending_cleanup();
                    if !pending
                        .iter()
                        .any(|entry| entry.same_record_identity(&candidate))
                    {
                        pending.push(candidate);
                    }
                }
            }
        }
        let mut remaining = Vec::new();
        for entry in pending {
            if !entry.owned || entry.record_id.is_empty() {
                continue;
            }
            if let Err(e) = self.delete_state(&entry).await {
                tracing::warn!(
                    "could not remove the previous management DNS record {}: {e}",
                    entry.fqdn
                );
                remaining.push(entry);
            }
        }
        state.with_pending_cleanup(remaining)
    }

    async fn reconcile_public_cname(
        &self,
        base_domain: &str,
        fqdn: &str,
        previous: Option<&DnsState>,
    ) -> Option<DnsState> {
        let base = base_domain.trim().to_ascii_lowercase();
        let fqdn = fqdn.trim().to_ascii_lowercase();
        if base.is_empty() || fqdn.is_empty() {
            return self.reconcile_no_record(previous).await;
        }
        self.reconcile_public_host(&fqdn, &base, previous).await
    }

    async fn delete_public_cname(&self, state: &mut DnsState) -> Result<(), String> {
        self.delete_management_record(state).await
    }

    async fn delete_management_record(&self, state: &mut DnsState) -> Result<(), String> {
        let mut errors = Vec::new();
        let live = state.clone();
        if state.refresh_pending && !(state.owned && !state.record_id.is_empty()) {
            // A previous delete removed the provider record but the zone
            // refresh failed: retry the refresh only (no second delete).
            if let Err(e) = self.retry_refresh_only(state).await {
                errors.push(e);
            }
        }
        if state.owned && !state.record_id.is_empty() {
            match self.delete_state(state).await {
                Ok(()) => {
                    state.owned = false;
                    state.record_id.clear();
                    state.refresh_pending = false;
                }
                Err(e) => {
                    if e.starts_with(RECORD_DELETED_REFRESH_PREFIX) {
                        // The live record is gone even though refresh failed;
                        // clear ownership and keep a retryable refresh-pending
                        // state so a caller restoring the domain can recreate
                        // it and the failed refresh is retried.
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
            if let Err(e) = self.delete_state(&pending).await {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::Exposure;

    #[test]
    fn only_ovh_and_cloudflare_support_app_records() {
        assert!(provider_supported("ovh"));
        assert!(provider_supported("cloudflare"));
        assert!(!provider_supported("rfc2136"));
        assert!(!provider_supported("passthrough"));
    }

    #[test]
    fn cname_targets_are_written_absolute_for_ovh() {
        assert_eq!(absolute("naslos.example.com"), "naslos.example.com.");
        assert_eq!(absolute("naslos.example.com."), "naslos.example.com.");
        assert_eq!(
            normalize_target("Naslos.Example.COM."),
            "naslos.example.com"
        );
    }

    fn record(subdomain: &str) -> Record {
        Record {
            name: "radarr".into(),
            exposure: Exposure {
                subdomain: subdomain.into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn matching_records_are_adopted_and_conflicts_are_left_alone() {
        let cname = ZoneRecord {
            id: "9".into(),
            record_type: "CNAME".into(),
            target: "Naslos.Example.NET.".into(),
        };
        assert_eq!(
            plan_action(
                std::slice::from_ref(&cname),
                None,
                false,
                "naslos.example.net",
                "app.example.com"
            ),
            Action::Keep {
                id: "9".into(),
                adopted: true
            }
        );
        assert_eq!(
            plan_action(
                std::slice::from_ref(&cname),
                Some("9"),
                true,
                "naslos.example.net",
                "app.example.com"
            ),
            Action::Keep {
                id: "9".into(),
                adopted: false
            }
        );
        assert!(matches!(
            plan_action(
                std::slice::from_ref(&cname),
                None,
                false,
                "other.example.net",
                "app.example.com"
            ),
            Action::Conflict(_)
        ));
        assert_eq!(
            plan_action(
                std::slice::from_ref(&cname),
                Some("9"),
                true,
                "other.example.net",
                "app.example.com"
            ),
            Action::Update("9".into())
        );
        let a = ZoneRecord {
            id: "3".into(),
            record_type: "A".into(),
            target: "1.2.3.4".into(),
        };
        assert!(matches!(
            plan_action(&[a], None, false, "naslos.example.net", "app.example.com"),
            Action::Conflict(_)
        ));
        assert_eq!(
            plan_action(&[], None, false, "naslos.example.net", "app.example.com"),
            Action::Create
        );
    }

    #[test]
    fn a_record_planning_follows_ownership_and_adoption_rules() {
        let a = |id: &str, target: &str| ZoneRecord {
            id: id.into(),
            record_type: "A".into(),
            target: target.into(),
        };
        // Matching pre-existing A: adopt, never own.
        assert_eq!(
            plan_a_action(
                &[a("9", "100.64.7.9")],
                None,
                false,
                "100.64.7.9",
                "nas.example.test"
            ),
            Action::Keep {
                id: "9".into(),
                adopted: true
            }
        );
        // Matching record we created: keep owned.
        assert_eq!(
            plan_a_action(
                &[a("9", "100.64.7.9")],
                Some("9"),
                true,
                "100.64.7.9",
                "nas.example.test"
            ),
            Action::Keep {
                id: "9".into(),
                adopted: false
            }
        );
        // Different target at an unowned name: conflict, leave untouched.
        assert!(matches!(
            plan_a_action(
                &[a("9", "100.64.7.8")],
                None,
                false,
                "100.64.7.9",
                "nas.example.test"
            ),
            Action::Conflict(_)
        ));
        // Our owned record with an old IP: update.
        assert_eq!(
            plan_a_action(
                &[a("9", "100.64.7.8")],
                Some("9"),
                true,
                "100.64.7.9",
                "nas.example.test"
            ),
            Action::Update("9".into())
        );
        // Any CNAME at the name conflicts.
        let cname = ZoneRecord {
            id: "3".into(),
            record_type: "CNAME".into(),
            target: "other.example.test".into(),
        };
        assert!(matches!(
            plan_a_action(&[cname], None, false, "100.64.7.9", "nas.example.test"),
            Action::Conflict(_)
        ));
        // Empty name: create.
        assert_eq!(
            plan_a_action(&[], None, false, "100.64.7.9", "nas.example.test"),
            Action::Create
        );
    }

    /// In-memory provider used to exercise the A-record reconciler without
    /// HTTP or Kubernetes.
    #[derive(Default)]
    struct FakeRecordApi {
        records: Mutex<Vec<ZoneRecord>>,
        next_id: Mutex<u32>,
        refreshed: Mutex<u32>,
        writes: Mutex<u32>,
        fail_refresh: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl RecordApi for FakeRecordApi {
        async fn zone_exists(&self, zone: &str) -> Result<bool, String> {
            Ok(zone == "example.test")
        }
        async fn find(&self, _zone: &str, fqdn: &str) -> Result<Vec<ZoneRecord>, String> {
            let _ = fqdn;
            Ok(self.records.lock().unwrap().clone())
        }
        async fn create_cname(
            &self,
            _zone: &str,
            _fqdn: &str,
            _target: &str,
        ) -> Result<String, String> {
            Err("not used".into())
        }
        async fn update_cname(&self, _zone: &str, _id: &str, _target: &str) -> Result<(), String> {
            Err("not used".into())
        }
        async fn create_a(&self, _zone: &str, _fqdn: &str, ip: &str) -> Result<String, String> {
            let mut id = self.next_id.lock().unwrap();
            *id += 1;
            let id = id.to_string();
            self.records.lock().unwrap().push(ZoneRecord {
                id: id.clone(),
                record_type: "A".into(),
                target: ip.to_string(),
            });
            *self.writes.lock().unwrap() += 1;
            Ok(id)
        }
        async fn update_a(&self, _zone: &str, id: &str, ip: &str) -> Result<(), String> {
            if let Some(record) = self.records.lock().unwrap().iter_mut().find(|r| r.id == id) {
                record.target = ip.to_string();
                *self.writes.lock().unwrap() += 1;
                return Ok(());
            }
            Err("record not found".into())
        }
        async fn delete(&self, _zone: &str, id: &str) -> Result<(), String> {
            self.records.lock().unwrap().retain(|r| r.id != id);
            *self.writes.lock().unwrap() += 1;
            Ok(())
        }
        async fn refresh(&self, _zone: &str) -> Result<(), String> {
            *self.refreshed.lock().unwrap() += 1;
            if self.fail_refresh.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("zone refresh failed".into());
            }
            Ok(())
        }
    }

    fn test_domain(provider: &str) -> crate::certs::Domain {
        crate::certs::Domain {
            base_domain: "example.test".into(),
            dns_provider: provider.into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn management_a_record_is_created_adopted_updated_and_conflict_checked() {
        let service = DnsService::new(
            None,
            "naslos-apps",
            Arc::new(crate::certs::Store::new("")),
            None,
        );
        let api = FakeRecordApi::default();
        let domain = test_domain("ovh");
        let first = service
            .reconcile_host_with_api(&api, &domain, "nas.example.test", "100.64.7.9", None)
            .await;
        assert_eq!(first.status, "ok");
        assert!(first.owned);
        assert_eq!(first.target, "100.64.7.9");
        assert_eq!(first.zone, "example.test");
        assert_eq!(*api.writes.lock().unwrap(), 1);
        assert_eq!(*api.refreshed.lock().unwrap(), 1);

        let same = service
            .reconcile_host_with_api(
                &api,
                &domain,
                "nas.example.test",
                "100.64.7.9",
                Some(&first),
            )
            .await;
        assert_eq!(same.status, "ok");
        assert_eq!(same.record_id, first.record_id);
        assert_eq!(*api.writes.lock().unwrap(), 1, "unchanged IP is a no-op");

        let moved = service
            .reconcile_host_with_api(
                &api,
                &domain,
                "nas.example.test",
                "100.64.7.10",
                Some(&same),
            )
            .await;
        assert_eq!(moved.status, "ok");
        assert_eq!(moved.record_id, same.record_id);
        assert_eq!(moved.target, "100.64.7.10");
        assert!(moved.owned);
        assert_eq!(*api.writes.lock().unwrap(), 2);

        // A different, unowned A record at the name is a conflict, not ours.
        let conflict_api = FakeRecordApi::default();
        conflict_api.records.lock().unwrap().push(ZoneRecord {
            id: "7".into(),
            record_type: "A".into(),
            target: "100.64.7.99".into(),
        });
        let conflict = service
            .reconcile_host_with_api(
                &conflict_api,
                &domain,
                "nas.example.test",
                "100.64.7.9",
                None,
            )
            .await;
        assert_eq!(conflict.status, "error");
        assert!(conflict.error.contains("different A record"));
        assert_eq!(
            conflict_api.records.lock().unwrap()[0].target,
            "100.64.7.99"
        );

        // A pre-existing matching A is adopted and stays not-owned.
        let adopt_api = FakeRecordApi::default();
        adopt_api.records.lock().unwrap().push(ZoneRecord {
            id: "8".into(),
            record_type: "A".into(),
            target: "100.64.7.9".into(),
        });
        let adopted = service
            .reconcile_host_with_api(&adopt_api, &domain, "nas.example.test", "100.64.7.9", None)
            .await;
        assert_eq!(adopted.status, "ok");
        assert!(!adopted.owned);
        assert_eq!(adopted.record_id, "8");
        assert_eq!(*adopt_api.writes.lock().unwrap(), 0);

        // Any other record type conflicts.
        let cname_api = FakeRecordApi::default();
        cname_api.records.lock().unwrap().push(ZoneRecord {
            id: "3".into(),
            record_type: "CNAME".into(),
            target: "other.example.test".into(),
        });
        let other = service
            .reconcile_host_with_api(&cname_api, &domain, "nas.example.test", "100.64.7.9", None)
            .await;
        assert_eq!(other.status, "error");
        assert!(other.error.contains("another DNS record"));
        assert_eq!(cname_api.records.lock().unwrap().len(), 1);

        // Non-IPv4 target is rejected as an error.
        let bad = service
            .reconcile_host_with_api(&api, &domain, "nas.example.test", "not-an-ip", None)
            .await;
        assert_eq!(bad.status, "error");
    }

    #[tokio::test]
    async fn error_state_preserves_the_previous_record_identity() {
        let previous = DnsState {
            fqdn: "nas.old.example.test".into(),
            target: "100.64.7.9".into(),
            provider: "ovh".into(),
            zone: "old.example.test".into(),
            record_id: "42".into(),
            owned: true,
            status: "ok".into(),
            error: String::new(),
            updated_at: None,
            base_domain: "old.example.test".into(),
            credentials_secret: "old-creds".into(),
            provider_config: std::collections::HashMap::new(),
            refresh_pending: false,
            pending_cleanup: None,
        };
        let service = DnsService::new(
            None,
            "naslos-apps",
            Arc::new(crate::certs::Store::new("")),
            None,
        );
        let api = FakeRecordApi::default();
        api.records.lock().unwrap().push(ZoneRecord {
            id: "7".into(),
            record_type: "CNAME".into(),
            target: "other.example.test".into(),
        });
        let failed = service
            .reconcile_host_with_api(
                &api,
                &test_domain("cloudflare"),
                "nas.new.example.test",
                "100.64.7.10",
                Some(&previous),
            )
            .await;
        assert_eq!(failed.status, "error");
        assert_eq!(failed.fqdn, "nas.old.example.test");
        assert_eq!(failed.provider, "ovh");
        assert_eq!(failed.zone, "old.example.test");
        assert_eq!(failed.base_domain, "old.example.test");
        assert_eq!(failed.record_id, "42");
        assert!(failed.owned);
        assert_eq!(failed.target, "100.64.7.9");
    }

    #[tokio::test]
    async fn refresh_failure_keeps_created_record_owned_and_deletable() {
        let service = DnsService::new(
            None,
            "naslos-apps",
            Arc::new(crate::certs::Store::new("")),
            None,
        );
        let api = FakeRecordApi::default();
        api.fail_refresh
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let mut domain = test_domain("ovh");
        domain.credentials_secret = "creds".into();
        let failed = service
            .reconcile_host_with_api(&api, &domain, "nas.example.test", "100.64.7.9", None)
            .await;
        assert_eq!(failed.status, "error");
        assert!(failed.error.contains("zone refresh failed"));
        assert!(
            failed.owned,
            "a created record stays owned on refresh failure"
        );
        assert!(!failed.record_id.is_empty(), "its id must be preserved");
        assert_eq!(failed.zone, "example.test");
        assert_eq!(failed.fqdn, "nas.example.test");
        assert_eq!(failed.credentials_secret, "creds");
        assert!(failed.refresh_pending, "a failed refresh stays pending");
        assert_eq!(api.records.lock().unwrap().len(), 1);
        let refreshes_after_create = *api.refreshed.lock().unwrap();

        // Retry while the provider still fails must retry refresh (Keep alone
        // must not flip the state back to ok).
        let still_failed = service
            .reconcile_host_with_api(
                &api,
                &domain,
                "nas.example.test",
                "100.64.7.9",
                Some(&failed),
            )
            .await;
        assert_eq!(still_failed.status, "error");
        assert!(still_failed.refresh_pending);
        assert_eq!(still_failed.record_id, failed.record_id);
        assert!(
            *api.refreshed.lock().unwrap() > refreshes_after_create,
            "pending refresh must be retried"
        );
        assert_eq!(*api.writes.lock().unwrap(), 1);

        // Retry after the refresh failure keeps the same owned record instead
        // of adopting it as a foreign record.
        api.fail_refresh
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let recovered = service
            .reconcile_host_with_api(
                &api,
                &domain,
                "nas.example.test",
                "100.64.7.9",
                Some(&still_failed),
            )
            .await;
        assert_eq!(recovered.status, "ok");
        assert!(recovered.owned);
        assert!(!recovered.refresh_pending);
        assert_eq!(recovered.record_id, failed.record_id);
        assert_eq!(*api.writes.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn refresh_failure_on_update_is_retried_until_ok() {
        let service = DnsService::new(
            None,
            "naslos-apps",
            Arc::new(crate::certs::Store::new("")),
            None,
        );
        let api = FakeRecordApi::default();
        let domain = test_domain("ovh");
        let mut domain = domain;
        domain.credentials_secret = "creds".into();
        let created = service
            .reconcile_host_with_api(&api, &domain, "nas.example.test", "100.64.7.9", None)
            .await;
        assert_eq!(created.status, "ok");
        let refreshes = *api.refreshed.lock().unwrap();

        api.fail_refresh
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let failed_update = service
            .reconcile_host_with_api(
                &api,
                &domain,
                "nas.example.test",
                "100.64.7.10",
                Some(&created),
            )
            .await;
        assert_eq!(failed_update.status, "error");
        assert!(failed_update.refresh_pending);
        assert_eq!(failed_update.target, "100.64.7.10");
        assert_eq!(failed_update.record_id, created.record_id);
        assert_eq!(*api.writes.lock().unwrap(), 2);

        api.fail_refresh
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let recovered = service
            .reconcile_host_with_api(
                &api,
                &domain,
                "nas.example.test",
                "100.64.7.10",
                Some(&failed_update),
            )
            .await;
        assert_eq!(recovered.status, "ok");
        assert!(!recovered.refresh_pending);
        assert_eq!(recovered.record_id, created.record_id);
        assert_eq!(recovered.target, "100.64.7.10");
        assert_eq!(*api.writes.lock().unwrap(), 2, "no second update");
        assert!(*api.refreshed.lock().unwrap() > refreshes);
    }

    #[derive(Default)]
    struct MoveMock {
        captured: Mutex<Vec<String>>,
        fail_delete: std::sync::atomic::AtomicBool,
    }

    async fn move_zone_records(
        axum::extract::State(mock): axum::extract::State<Arc<MoveMock>>,
        axum::extract::Path(zone): axum::extract::Path<String>,
        axum::extract::Query(query): axum::extract::Query<
            std::collections::HashMap<String, String>,
        >,
    ) -> axum::Json<serde_json::Value> {
        let sub = query.get("subDomain").cloned().unwrap_or_default();
        mock.captured
            .lock()
            .unwrap()
            .push(format!("LIST {zone} {sub}"));
        if zone == "new.example.test" && sub == "nas" {
            axum::Json(serde_json::json!(["8"]))
        } else {
            axum::Json(serde_json::json!([]))
        }
    }

    async fn move_record_detail(
        axum::extract::State(mock): axum::extract::State<Arc<MoveMock>>,
        axum::extract::Path((zone, id)): axum::extract::Path<(String, String)>,
    ) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
        mock.captured
            .lock()
            .unwrap()
            .push(format!("DETAIL {zone}/{id}"));
        if zone == "new.example.test" && id == "8" {
            (
                axum::http::StatusCode::OK,
                axum::Json(serde_json::json!({
                    "id": 8, "fieldType": "A", "target": "100.64.7.9"
                })),
            )
        } else {
            (
                axum::http::StatusCode::NOT_FOUND,
                axum::Json(serde_json::json!({})),
            )
        }
    }

    async fn move_record_delete(
        axum::extract::State(mock): axum::extract::State<Arc<MoveMock>>,
        axum::extract::Path((zone, id)): axum::extract::Path<(String, String)>,
    ) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
        mock.captured
            .lock()
            .unwrap()
            .push(format!("DELETE {zone}/{id}"));
        if mock.fail_delete.load(std::sync::atomic::Ordering::SeqCst) {
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(serde_json::json!({ "message": "delete failed" })),
            )
        } else {
            (
                axum::http::StatusCode::OK,
                axum::Json(serde_json::json!({})),
            )
        }
    }

    async fn move_zone_refresh(
        axum::extract::State(mock): axum::extract::State<Arc<MoveMock>>,
        axum::extract::Path(zone): axum::extract::Path<String>,
    ) -> axum::Json<serde_json::Value> {
        mock.captured
            .lock()
            .unwrap()
            .push(format!("REFRESH {zone}"));
        axum::Json(serde_json::json!({}))
    }

    fn move_mock(mock: Arc<MoveMock>) -> axum::Router {
        use axum::routing::{get, post};
        axum::Router::new()
            .route("/domain/zone/{zone}/record", get(move_zone_records))
            .route(
                "/domain/zone/{zone}/record/{id}",
                get(move_record_detail).delete(move_record_delete),
            )
            .route("/domain/zone/{zone}/refresh", post(move_zone_refresh))
            .with_state(mock)
    }

    #[tokio::test]
    async fn domain_move_to_existing_adopted_record_deletes_previous_owned_record() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("kubectl");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '%s' '{\"apiVersion\":\"v1\",\"kind\":\"Secret\",\"metadata\":{\"name\":\"creds\"},\"data\":{\"applicationKey\":\"YWs=\",\"applicationSecret\":\"YXM=\",\"consumerKey\":\"Y2s=\"}}'\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let kube = Arc::new(crate::kube::Client::with_binary(
            script.to_string_lossy().to_string(),
            "naslos-apps",
        ));
        let domains_path = dir.path().join("domains.json").display().to_string();
        let domains = Arc::new(crate::certs::Store::new(&domains_path));
        domains.load().unwrap();
        domains
            .upsert(crate::certs::Domain {
                base_domain: "new.example.test".into(),
                dns_provider: "ovh".into(),
                credentials_secret: "creds".into(),
                provider_config: HashMap::from([("endpoint".to_string(), "ovh-eu".to_string())]),
                ..Default::default()
            })
            .unwrap();
        let mock = Arc::new(MoveMock::default());
        let base = spawn(move_mock(mock.clone())).await;
        let service = DnsService::new(Some(kube), "naslos-apps", domains, None)
            .with_endpoints(Some(base), None);
        let previous = DnsState {
            fqdn: "nas.old.example.test".into(),
            target: "100.64.7.9".into(),
            provider: "ovh".into(),
            zone: "old.example.test".into(),
            record_id: "42".into(),
            owned: true,
            status: "ok".into(),
            error: String::new(),
            updated_at: None,
            base_domain: "old.example.test".into(),
            credentials_secret: "creds".into(),
            provider_config: HashMap::from([("endpoint".to_string(), "ovh-eu".to_string())]),
            refresh_pending: false,
            pending_cleanup: None,
        };

        // Target already has a matching A record (adopted, never owned): the
        // previous owned record must still be deleted.
        let adopted = service
            .reconcile_management_record(
                "new.example.test",
                "nas.new.example.test",
                "100.64.7.9",
                Some(&previous),
            )
            .await;
        assert_eq!(adopted.status, "ok");
        assert!(!adopted.owned, "pre-existing target record stays adopted");
        assert_eq!(adopted.record_id, "8");
        assert_eq!(adopted.fqdn, "nas.new.example.test");
        let captured = mock.captured.lock().unwrap().clone();
        assert!(
            captured.contains(&"DELETE old.example.test/42".to_string()),
            "{captured:?}"
        );
        assert!(
            captured.contains(&"REFRESH old.example.test".to_string()),
            "{captured:?}"
        );

        // A failed cleanup keeps the NEW adopted state and carries the
        // previous owned identity as pending cleanup for the next reconcile.
        mock.captured.lock().unwrap().clear();
        mock.fail_delete
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let failed = service
            .reconcile_management_record(
                "new.example.test",
                "nas.new.example.test",
                "100.64.7.9",
                Some(&previous),
            )
            .await;
        assert_eq!(failed.status, "ok");
        assert!(!failed.owned);
        assert_eq!(failed.fqdn, "nas.new.example.test");
        assert_eq!(failed.record_id, "8");
        let pending = failed
            .pending_cleanup
            .as_deref()
            .expect("previous owned record pending cleanup");
        assert_eq!(pending.fqdn, "nas.old.example.test");
        assert_eq!(pending.record_id, "42");
        assert!(pending.owned);
        assert!(pending.pending_cleanup.is_none());

        mock.captured.lock().unwrap().clear();
        mock.fail_delete
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let retried = service
            .reconcile_management_record(
                "new.example.test",
                "nas.new.example.test",
                "100.64.7.9",
                Some(&failed),
            )
            .await;
        assert_eq!(retried.status, "ok");
        assert!(!retried.owned);
        assert_eq!(retried.record_id, "8");
        assert!(retried.pending_cleanup.is_none());
        let captured = mock.captured.lock().unwrap().clone();
        assert!(
            captured.contains(&"DELETE old.example.test/42".to_string()),
            "{captured:?}"
        );
    }

    #[derive(Default)]
    struct CreateMock {
        captured: Mutex<Vec<String>>,
        fail_delete_old: std::sync::atomic::AtomicBool,
        next_id: Mutex<u32>,
        new_record: Mutex<Option<String>>,
    }

    async fn create_zone_records(
        axum::extract::State(mock): axum::extract::State<Arc<CreateMock>>,
        axum::extract::Path(zone): axum::extract::Path<String>,
        axum::extract::Query(query): axum::extract::Query<
            std::collections::HashMap<String, String>,
        >,
    ) -> axum::Json<serde_json::Value> {
        let sub = query.get("subDomain").cloned().unwrap_or_default();
        mock.captured
            .lock()
            .unwrap()
            .push(format!("LIST {zone} {sub}"));
        if zone == "new.example.test" && sub == "nas" {
            match mock.new_record.lock().unwrap().clone() {
                Some(id) => axum::Json(serde_json::json!([id])),
                None => axum::Json(serde_json::json!([])),
            }
        } else {
            axum::Json(serde_json::json!([]))
        }
    }

    async fn create_record_detail(
        axum::extract::State(mock): axum::extract::State<Arc<CreateMock>>,
        axum::extract::Path((zone, id)): axum::extract::Path<(String, String)>,
    ) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
        mock.captured
            .lock()
            .unwrap()
            .push(format!("DETAIL {zone}/{id}"));
        let current = mock.new_record.lock().unwrap().clone();
        if zone == "new.example.test" && current.as_deref() == Some(id.as_str()) {
            (
                axum::http::StatusCode::OK,
                axum::Json(serde_json::json!({
                    "id": id.parse::<u32>().unwrap_or(0),
                    "fieldType": "A",
                    "target": "100.64.7.9"
                })),
            )
        } else {
            (
                axum::http::StatusCode::NOT_FOUND,
                axum::Json(serde_json::json!({})),
            )
        }
    }

    async fn create_record(
        axum::extract::State(mock): axum::extract::State<Arc<CreateMock>>,
        axum::extract::Path(zone): axum::extract::Path<String>,
        axum::Json(body): axum::Json<serde_json::Value>,
    ) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
        mock.captured
            .lock()
            .unwrap()
            .push(format!("CREATE {zone} {}", body));
        if zone != "new.example.test" || body.get("fieldType") != Some(&serde_json::json!("A")) {
            return (
                axum::http::StatusCode::BAD_REQUEST,
                axum::Json(serde_json::json!({})),
            );
        }
        let mut next = mock.next_id.lock().unwrap();
        *next += 1;
        let id = *next;
        *mock.new_record.lock().unwrap() = Some(id.to_string());
        (
            axum::http::StatusCode::OK,
            axum::Json(serde_json::json!({ "id": id })),
        )
    }

    async fn create_record_delete(
        axum::extract::State(mock): axum::extract::State<Arc<CreateMock>>,
        axum::extract::Path((zone, id)): axum::extract::Path<(String, String)>,
    ) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
        mock.captured
            .lock()
            .unwrap()
            .push(format!("DELETE {zone}/{id}"));
        if zone == "old.example.test" && id == "42" {
            if mock
                .fail_delete_old
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(serde_json::json!({ "message": "delete failed" })),
                );
            }
            return (
                axum::http::StatusCode::OK,
                axum::Json(serde_json::json!({})),
            );
        }
        if zone == "new.example.test" {
            let mut current = mock.new_record.lock().unwrap();
            if current.as_deref() == Some(id.as_str()) {
                *current = None;
                return (
                    axum::http::StatusCode::OK,
                    axum::Json(serde_json::json!({})),
                );
            }
        }
        if zone == "later.example.test" && id == "77" {
            return (
                axum::http::StatusCode::OK,
                axum::Json(serde_json::json!({})),
            );
        }
        (
            axum::http::StatusCode::NOT_FOUND,
            axum::Json(serde_json::json!({})),
        )
    }

    async fn create_zone_refresh(
        axum::extract::State(mock): axum::extract::State<Arc<CreateMock>>,
        axum::extract::Path(zone): axum::extract::Path<String>,
    ) -> axum::Json<serde_json::Value> {
        mock.captured
            .lock()
            .unwrap()
            .push(format!("REFRESH {zone}"));
        axum::Json(serde_json::json!({}))
    }

    fn create_mock(mock: Arc<CreateMock>) -> axum::Router {
        use axum::routing::{get, post};
        axum::Router::new()
            .route(
                "/domain/zone/{zone}/record",
                get(create_zone_records).post(create_record),
            )
            .route(
                "/domain/zone/{zone}/record/{id}",
                get(create_record_detail).delete(create_record_delete),
            )
            .route("/domain/zone/{zone}/refresh", post(create_zone_refresh))
            .with_state(mock)
    }

    async fn create_move_fixture(
        mock: Arc<CreateMock>,
    ) -> (tempfile::TempDir, DnsService, DnsState) {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("kubectl");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '%s' '{\"apiVersion\":\"v1\",\"kind\":\"Secret\",\"metadata\":{\"name\":\"creds\"},\"data\":{\"applicationKey\":\"YWs=\",\"applicationSecret\":\"YXM=\",\"consumerKey\":\"Y2s=\"}}'\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let kube = Arc::new(crate::kube::Client::with_binary(
            script.to_string_lossy().to_string(),
            "naslos-apps",
        ));
        let domains_path = dir.path().join("domains.json").display().to_string();
        let domains = Arc::new(crate::certs::Store::new(&domains_path));
        domains.load().unwrap();
        domains
            .upsert(crate::certs::Domain {
                base_domain: "new.example.test".into(),
                dns_provider: "ovh".into(),
                credentials_secret: "creds".into(),
                provider_config: HashMap::from([("endpoint".to_string(), "ovh-eu".to_string())]),
                ..Default::default()
            })
            .unwrap();
        let base = spawn(create_mock(mock.clone())).await;
        let service = DnsService::new(Some(kube), "naslos-apps", domains, None)
            .with_endpoints(Some(base), None);
        let previous = DnsState {
            fqdn: "nas.old.example.test".into(),
            target: "100.64.7.9".into(),
            provider: "ovh".into(),
            zone: "old.example.test".into(),
            record_id: "42".into(),
            owned: true,
            status: "ok".into(),
            error: String::new(),
            updated_at: None,
            base_domain: "old.example.test".into(),
            credentials_secret: "creds".into(),
            provider_config: HashMap::from([("endpoint".to_string(), "ovh-eu".to_string())]),
            refresh_pending: false,
            pending_cleanup: None,
        };
        (dir, service, previous)
    }

    #[tokio::test]
    async fn domain_move_cleanup_failure_preserves_new_owned_record_and_retries() {
        let mock = Arc::new(CreateMock {
            next_id: Mutex::new(20),
            ..Default::default()
        });
        let (_dir, service, previous) = create_move_fixture(mock.clone()).await;
        mock.fail_delete_old
            .store(true, std::sync::atomic::Ordering::SeqCst);

        // Move to an empty domain: the new record is created and stays owned
        // while the failed deletion of the previous owned record is pending.
        let moved = service
            .reconcile_management_record(
                "new.example.test",
                "nas.new.example.test",
                "100.64.7.9",
                Some(&previous),
            )
            .await;
        assert_eq!(moved.status, "ok");
        assert!(moved.owned, "the newly created record must stay owned");
        assert_eq!(moved.fqdn, "nas.new.example.test");
        assert_eq!(moved.target, "100.64.7.9");
        assert_eq!(moved.record_id, "21");
        let pending = moved
            .pending_cleanup
            .as_deref()
            .expect("previous owned record pending cleanup");
        assert_eq!(pending.fqdn, "nas.old.example.test");
        assert_eq!(pending.record_id, "42");
        assert!(pending.owned);
        let captured = mock.captured.lock().unwrap().clone();
        assert!(
            captured
                .iter()
                .any(|call| call.starts_with("CREATE new.example.test")),
            "{captured:?}"
        );
        assert!(
            captured.contains(&"DELETE old.example.test/42".to_string()),
            "{captured:?}"
        );
        assert!(
            !captured.contains(&"DELETE new.example.test/21".to_string()),
            "{captured:?}"
        );

        // Retry: the previous record is deleted and the new record remains the
        // owned, tracked record.
        mock.fail_delete_old
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let mut retried = service
            .reconcile_management_record(
                "new.example.test",
                "nas.new.example.test",
                "100.64.7.9",
                Some(&moved),
            )
            .await;
        assert_eq!(retried.status, "ok");
        assert!(retried.owned);
        assert_eq!(retried.record_id, "21");
        assert!(retried.pending_cleanup.is_none());
        assert_eq!(mock.new_record.lock().unwrap().as_deref(), Some("21"));

        // Disconnect/removal deletes the new owned record.
        service
            .delete_management_record(&mut retried)
            .await
            .unwrap();
        assert!(mock.new_record.lock().unwrap().is_none());
        let captured = mock.captured.lock().unwrap().clone();
        assert!(
            captured.contains(&"DELETE new.example.test/21".to_string()),
            "{captured:?}"
        );
        assert!(
            captured.contains(&"REFRESH new.example.test".to_string()),
            "{captured:?}"
        );
    }

    #[tokio::test]
    async fn domain_move_reusing_record_id_in_another_zone_cleans_previous_record() {
        let mock = Arc::new(CreateMock {
            next_id: Mutex::new(41),
            ..Default::default()
        });
        let (_dir, service, previous) = create_move_fixture(mock.clone()).await;
        assert_eq!(previous.record_id, "42");
        assert_eq!(previous.zone, "old.example.test");
        mock.fail_delete_old
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let moved = service
            .reconcile_management_record(
                "new.example.test",
                "nas.new.example.test",
                "100.64.7.9",
                Some(&previous),
            )
            .await;
        assert_eq!(moved.status, "ok");
        assert!(moved.owned);
        assert_eq!(moved.record_id, "42", "new zone reuses the old record id");
        assert_eq!(moved.zone, "new.example.test");
        assert!(
            moved.pending_cleanup.is_none(),
            "previous owned record must be cleaned even when the new zone reuses its id"
        );
        let captured = mock.captured.lock().unwrap().clone();
        assert!(
            captured.contains(&"DELETE old.example.test/42".to_string()),
            "{captured:?}"
        );
        assert!(
            captured.contains(&"REFRESH old.example.test".to_string()),
            "{captured:?}"
        );
    }

    #[tokio::test]
    async fn delete_management_record_continues_past_failing_pending_entry() {
        let mock = Arc::new(CreateMock {
            next_id: Mutex::new(20),
            ..Default::default()
        });
        let (_dir, service, previous) = create_move_fixture(mock.clone()).await;
        let mut head = previous;
        let later = DnsState {
            fqdn: "nas.later.example.test".into(),
            target: "100.64.7.9".into(),
            provider: "ovh".into(),
            zone: "later.example.test".into(),
            record_id: "77".into(),
            owned: true,
            status: "ok".into(),
            error: String::new(),
            updated_at: None,
            base_domain: "later.example.test".into(),
            credentials_secret: "creds".into(),
            provider_config: HashMap::from([("endpoint".to_string(), "ovh-eu".to_string())]),
            refresh_pending: false,
            pending_cleanup: None,
        };
        head.pending_cleanup = Some(Box::new(later));
        let mut state = DnsState {
            fqdn: "nas.new.example.test".into(),
            target: "100.64.7.9".into(),
            provider: "ovh".into(),
            zone: "new.example.test".into(),
            record_id: "21".into(),
            owned: false,
            status: "ok".into(),
            error: String::new(),
            updated_at: None,
            base_domain: "new.example.test".into(),
            credentials_secret: "creds".into(),
            provider_config: HashMap::from([("endpoint".to_string(), "ovh-eu".to_string())]),
            refresh_pending: false,
            pending_cleanup: Some(Box::new(head)),
        };
        mock.fail_delete_old
            .store(true, std::sync::atomic::Ordering::SeqCst);

        let result = service.delete_management_record(&mut state).await;
        assert!(result.is_err(), "the failing head is reported");
        assert_eq!(state.record_id, "21");
        assert!(!state.owned);
        let remaining = state.pending_cleanup_list();
        assert_eq!(remaining.len(), 1, "{remaining:?}");
        assert_eq!(remaining[0].record_id, "42");
        assert!(remaining[0].pending_cleanup.is_none());
        let captured = mock.captured.lock().unwrap().clone();
        assert!(
            captured.contains(&"DELETE old.example.test/42".to_string()),
            "{captured:?}"
        );
        assert!(
            captured.contains(&"DELETE later.example.test/77".to_string()),
            "later pending entry must still be attempted: {captured:?}"
        );
        assert!(
            captured.contains(&"REFRESH later.example.test".to_string()),
            "{captured:?}"
        );
    }

    #[test]
    fn provider_config_serialization_filters_legacy_credentials() {
        let state = DnsState {
            fqdn: "nas.example.test".into(),
            provider: "ovh".into(),
            provider_config: std::collections::HashMap::from([
                ("endpoint".to_string(), "ovh-eu".to_string()),
                ("applicationKey".to_string(), "legacy-key".to_string()),
                ("applicationSecret".to_string(), "legacy-secret".to_string()),
            ]),
            ..Default::default()
        };
        let json = serde_json::to_string(&state).unwrap();
        assert!(json.contains("ovh-eu"), "{json}");
        assert!(!json.contains("legacy-key"), "{json}");
        assert!(!json.contains("legacy-secret"), "{json}");
        let mut sanitized = state;
        sanitized.sanitize();
        assert!(!sanitized.provider_config.contains_key("applicationKey"));
        assert_eq!(sanitized.provider_config["endpoint"], "ovh-eu");
    }

    #[test]
    fn identity_domain_uses_the_persisted_provider_and_secret() {
        let state = DnsState {
            base_domain: "example.test".into(),
            provider: "ovh".into(),
            credentials_secret: "old-creds".into(),
            provider_config: std::collections::HashMap::from([(
                "endpoint".to_string(),
                "ovh-eu".to_string(),
            )]),
            ..Default::default()
        };
        let identity = DnsService::identity_domain(&state).unwrap();
        assert_eq!(identity.dns_provider, "ovh");
        assert_eq!(identity.credentials_secret, "old-creds");
        assert_eq!(identity.provider_config["endpoint"], "ovh-eu");
        assert!(DnsService::identity_domain(&DnsState::default()).is_none());
    }

    type Captured = Arc<Mutex<Vec<(String, String)>>>;

    fn capture(captured: &Captured, method: &str, body: impl Into<String>) {
        captured
            .lock()
            .unwrap()
            .push((method.to_string(), body.into()));
    }

    fn bodies(captured: &Captured) -> Vec<String> {
        captured
            .lock()
            .unwrap()
            .iter()
            .map(|(_, body)| body.clone())
            .collect()
    }

    async fn spawn(router: axum::Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        format!("http://{addr}")
    }

    fn ovh_mock(captured: Captured) -> axum::Router {
        use axum::{extract::Query, routing::get, Json, Router};
        use std::collections::HashMap;
        let list = {
            let captured = captured.clone();
            move |Query(query): Query<HashMap<String, String>>| {
                let captured = captured.clone();
                async move {
                    capture(
                        &captured,
                        "LIST",
                        query.get("subDomain").cloned().unwrap_or_default(),
                    );
                    Json(serde_json::json!([11]))
                }
            }
        };
        let detail = {
            let captured = captured.clone();
            move || {
                let captured = captured.clone();
                async move {
                    capture(&captured, "DETAIL", "");
                    Json(serde_json::json!({
                        "id": 11, "fieldType": "CNAME", "target": "old.example.net."
                    }))
                }
            }
        };
        let create = {
            let captured = captured.clone();
            move |Json(body): Json<serde_json::Value>| {
                let captured = captured.clone();
                async move {
                    capture(&captured, "CREATE", body.to_string());
                    Json(serde_json::json!({ "id": 12 }))
                }
            }
        };
        let update = {
            let captured = captured.clone();
            move |Json(body): Json<serde_json::Value>| {
                let captured = captured.clone();
                async move {
                    capture(&captured, "UPDATE", body.to_string());
                    Json(serde_json::json!({}))
                }
            }
        };
        let remove = {
            let captured = captured.clone();
            move || {
                let captured = captured.clone();
                async move {
                    capture(&captured, "DELETE", "");
                    Json(serde_json::json!({}))
                }
            }
        };
        let refresh = {
            let captured = captured.clone();
            move || {
                let captured = captured.clone();
                async move {
                    capture(&captured, "REFRESH", "");
                    Json(serde_json::json!({}))
                }
            }
        };
        Router::new()
            .route(
                "/domain/zone/example.com",
                get(|| async { Json(serde_json::json!({})) }),
            )
            .route("/domain/zone/example.com/record", get(list).post(create))
            .route(
                "/domain/zone/example.com/record/{id}",
                get(detail).put(update).delete(remove),
            )
            .route(
                "/domain/zone/example.com/refresh",
                axum::routing::post(refresh),
            )
    }

    #[tokio::test]
    async fn ovh_records_create_update_and_delete() {
        let captured: Captured = Arc::new(Mutex::new(Vec::new()));
        let base = spawn(ovh_mock(captured.clone())).await;
        let api = OvhRecords::new(ddns::default_client(), &base, "ak", "as", "ck");

        assert!(api.zone_exists("example.com").await.unwrap());
        assert!(!api.zone_exists("other.com").await.unwrap());
        assert!(!api.zone_exists("forbidden.com").await.unwrap());

        let found = api.find("example.com", "radarr.example.com").await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].record_type, "CNAME");
        assert_eq!(found[0].target, "old.example.net.");

        let id = api
            .create_cname("example.com", "radarr.example.com", "naslos.example.net")
            .await
            .unwrap();
        assert_eq!(id, "12");
        api.update_cname("example.com", "11", "naslos.example.net")
            .await
            .unwrap();
        let id = api
            .create_a("example.com", "nas.example.com", "100.64.7.9")
            .await
            .unwrap();
        assert_eq!(id, "12");
        api.update_a("example.com", "11", "100.64.7.10")
            .await
            .unwrap();
        api.delete("example.com", "11").await.unwrap();
        api.refresh("example.com").await.unwrap();

        let bodies = bodies(&captured);
        assert!(bodies
            .iter()
            .any(|body| body.contains(r#""subDomain":"radarr""#)));
        assert!(bodies
            .iter()
            .any(|body| body.contains(r#""target":"naslos.example.net.""#)));
        assert!(bodies
            .iter()
            .any(|body| body.contains(r#""fieldType":"A""#)));
        assert!(bodies
            .iter()
            .any(|body| body.contains(r#""target":"100.64.7.9""#)));
        assert!(bodies
            .iter()
            .any(|body| body.contains(r#""target":"100.64.7.10""#)));
    }

    fn cloudflare_mock(captured: Captured) -> axum::Router {
        use axum::{extract::Query, routing::get, Json, Router};
        use std::collections::HashMap;
        let zones = move |Query(_query): Query<HashMap<String, String>>| async move {
            Json(serde_json::json!({
                "success": true, "result": [{ "id": "z1", "name": "example.com" }]
            }))
        };
        let list = {
            let captured = captured.clone();
            move |Query(query): Query<HashMap<String, String>>| {
                let captured = captured.clone();
                async move {
                    capture(
                        &captured,
                        "LIST",
                        query.get("name").cloned().unwrap_or_default(),
                    );
                    Json(serde_json::json!({
                        "success": true,
                        "result": [{ "id": "r1", "type": "CNAME", "content": "old.example.net" }]
                    }))
                }
            }
        };
        let create = {
            let captured = captured.clone();
            move |Json(body): Json<serde_json::Value>| {
                let captured = captured.clone();
                async move {
                    capture(&captured, "CREATE", body.to_string());
                    Json(serde_json::json!({ "success": true, "result": { "id": "r2" } }))
                }
            }
        };
        let update = {
            let captured = captured.clone();
            move |Json(body): Json<serde_json::Value>| {
                let captured = captured.clone();
                async move {
                    capture(&captured, "UPDATE", body.to_string());
                    Json(serde_json::json!({ "success": true, "result": {} }))
                }
            }
        };
        let remove = {
            let captured = captured.clone();
            move || {
                let captured = captured.clone();
                async move {
                    capture(&captured, "DELETE", "");
                    Json(serde_json::json!({ "success": true, "result": {} }))
                }
            }
        };
        Router::new()
            .route("/zones", get(zones))
            .route("/zones/z1/dns_records", get(list).post(create))
            .route(
                "/zones/z1/dns_records/r1",
                axum::routing::patch(update).delete(remove),
            )
    }

    #[tokio::test]
    async fn cloudflare_records_are_unproxied_and_updated() {
        let captured: Captured = Arc::new(Mutex::new(Vec::new()));
        let base = spawn(cloudflare_mock(captured.clone())).await;
        let api = CloudflareRecords::new(ddns::default_client(), &base, "token");

        assert!(api.zone_exists("example.com").await.unwrap());
        let found = api.find("example.com", "radarr.example.com").await.unwrap();
        assert_eq!(found[0].id, "r1");
        assert_eq!(found[0].target, "old.example.net");

        let id = api
            .create_cname("example.com", "radarr.example.com", "naslos.example.net")
            .await
            .unwrap();
        assert_eq!(id, "r2");
        api.update_cname("example.com", "r1", "naslos.example.net")
            .await
            .unwrap();
        let id = api
            .create_a("example.com", "nas.example.com", "100.64.7.9")
            .await
            .unwrap();
        assert_eq!(id, "r2");
        api.update_a("example.com", "r1", "100.64.7.10")
            .await
            .unwrap();
        api.delete("example.com", "r1").await.unwrap();

        let bodies = bodies(&captured);
        assert!(bodies
            .iter()
            .any(|body| body.contains(r#""content":"naslos.example.net""#)));
        assert!(bodies
            .iter()
            .any(|body| body.contains(r#""proxied":false"#)));
        assert!(bodies.iter().any(|body| body.contains(r#""type":"A""#)));
        assert!(bodies
            .iter()
            .any(|body| body.contains(r#""content":"100.64.7.9""#)));
        assert!(bodies
            .iter()
            .any(|body| body.contains(r#""content":"100.64.7.10""#)));
        assert!(bodies.iter().any(|body| body == "radarr.example.com"));
    }

    #[test]
    fn a_record_without_a_subdomain_is_not_desired() {
        let service = DnsService::new(
            None,
            "naslos-apps",
            Arc::new(crate::certs::Store::new("")),
            Some(Arc::new(ddns::Store::new(""))),
        );
        let state = futures::executor::block_on(service.reconcile(&record(""), "example.com"));
        assert!(state.is_none());
    }
}

#[cfg(test)]
mod private_exposure_tests {
    use super::*;
    use crate::apps::{Exposure, ExposureLevel, Record, RemoteExposure};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::RwLock;

    #[derive(Default)]
    struct MatrixApi {
        records: Mutex<Vec<(String, ZoneRecord)>>,
        next_id: Mutex<u32>,
        writes: Mutex<Vec<String>>,
        fail_delete: AtomicBool,
        fail_create: AtomicBool,
        fail_refresh: AtomicBool,
    }

    impl MatrixApi {
        fn snapshot(&self) -> Vec<(String, String, String)> {
            let mut out: Vec<_> = self
                .records
                .lock()
                .unwrap()
                .iter()
                .map(|(fqdn, record)| {
                    (
                        fqdn.clone(),
                        record.record_type.clone(),
                        record.target.clone(),
                    )
                })
                .collect();
            out.sort();
            out
        }
        fn writes(&self) -> Vec<String> {
            self.writes.lock().unwrap().clone()
        }
        fn record_writes(&self) -> Vec<String> {
            self.writes
                .lock()
                .unwrap()
                .iter()
                .filter(|line| {
                    line.starts_with("CREATE")
                        || line.starts_with("UPDATE")
                        || line.starts_with("DELETE")
                })
                .cloned()
                .collect()
        }
        fn id_for(&self, fqdn: &str) -> String {
            self.records
                .lock()
                .unwrap()
                .iter()
                .find(|(name, _)| name == fqdn)
                .map(|(_, record)| record.id.clone())
                .expect("record present")
        }
    }

    #[async_trait::async_trait]
    impl RecordApi for MatrixApi {
        async fn zone_exists(&self, zone: &str) -> Result<bool, String> {
            Ok(zone == "example.test" || zone == "apps.example.test")
        }
        async fn find(&self, _zone: &str, fqdn: &str) -> Result<Vec<ZoneRecord>, String> {
            Ok(self
                .records
                .lock()
                .unwrap()
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case(fqdn))
                .map(|(_, record)| record.clone())
                .collect())
        }
        async fn create_cname(
            &self,
            _zone: &str,
            fqdn: &str,
            target: &str,
        ) -> Result<String, String> {
            if self.fail_create.load(Ordering::SeqCst) {
                return Err("create failed".into());
            }
            let mut next = self.next_id.lock().unwrap();
            *next += 1;
            let id = format!("c{next}");
            self.records.lock().unwrap().push((
                fqdn.to_string(),
                ZoneRecord {
                    id: id.clone(),
                    record_type: "CNAME".into(),
                    target: target.to_string(),
                },
            ));
            self.writes
                .lock()
                .unwrap()
                .push(format!("CREATE CNAME {fqdn} {target}"));
            Ok(id)
        }
        async fn update_cname(&self, _zone: &str, id: &str, target: &str) -> Result<(), String> {
            let mut records = self.records.lock().unwrap();
            let (_, record) = records
                .iter_mut()
                .find(|(_, record)| record.id == id)
                .ok_or_else(|| "record not found".to_string())?;
            record.target = target.to_string();
            self.writes
                .lock()
                .unwrap()
                .push(format!("UPDATE CNAME {id} {target}"));
            Ok(())
        }
        async fn create_a(&self, _zone: &str, fqdn: &str, ip: &str) -> Result<String, String> {
            if self.fail_create.load(Ordering::SeqCst) {
                return Err("create failed".into());
            }
            let mut next = self.next_id.lock().unwrap();
            *next += 1;
            let id = format!("a{next}");
            self.records.lock().unwrap().push((
                fqdn.to_string(),
                ZoneRecord {
                    id: id.clone(),
                    record_type: "A".into(),
                    target: ip.to_string(),
                },
            ));
            self.writes
                .lock()
                .unwrap()
                .push(format!("CREATE A {fqdn} {ip}"));
            Ok(id)
        }
        async fn update_a(&self, _zone: &str, id: &str, ip: &str) -> Result<(), String> {
            let mut records = self.records.lock().unwrap();
            let (_, record) = records
                .iter_mut()
                .find(|(_, record)| record.id == id)
                .ok_or_else(|| "record not found".to_string())?;
            record.target = ip.to_string();
            self.writes
                .lock()
                .unwrap()
                .push(format!("UPDATE A {id} {ip}"));
            Ok(())
        }
        async fn delete(&self, _zone: &str, id: &str) -> Result<(), String> {
            if self.fail_delete.load(Ordering::SeqCst) {
                return Err("delete failed".into());
            }
            self.records
                .lock()
                .unwrap()
                .retain(|(_, record)| record.id != id);
            self.writes.lock().unwrap().push(format!("DELETE {id}"));
            Ok(())
        }
        async fn refresh(&self, zone: &str) -> Result<(), String> {
            self.writes.lock().unwrap().push(format!("REFRESH {zone}"));
            if self.fail_refresh.load(Ordering::SeqCst) {
                return Err("refresh failed".into());
            }
            Ok(())
        }
    }

    fn domain(base: &str, app_records: Option<&str>) -> crate::certs::Domain {
        crate::certs::Domain {
            base_domain: base.into(),
            dns_provider: "ovh".into(),
            app_records_ddns_entry: app_records.map(str::to_string),
            ..Default::default()
        }
    }

    fn ddns_entry() -> ddns::Entry {
        ddns::Entry {
            id: "naslos".into(),
            provider: "ovh".into(),
            zone: "example.net".into(),
            record: "naslos".into(),
            record_type: "A".into(),
            enabled: true,
            ..Default::default()
        }
    }

    fn active_context() -> RemoteExposure {
        RemoteExposure {
            known: true,
            connected: true,
            netbird_ip: Some("100.64.7.9".into()),
            managed_domain: Some("example.test".into()),
        }
    }

    struct Fixture {
        service: DnsService,
        api: Arc<MatrixApi>,
        context: Arc<RwLock<RemoteExposure>>,
    }

    fn make_fixture(
        domains: Vec<crate::certs::Domain>,
        entries: Vec<ddns::Entry>,
        context: RemoteExposure,
    ) -> Fixture {
        let domains_store = Arc::new(crate::certs::Store::new(""));
        domains_store.load().unwrap();
        for dom in domains {
            domains_store.upsert(dom).unwrap();
        }
        let ddns_store = Arc::new(ddns::Store::new(""));
        for entry in entries {
            ddns_store.put(entry).unwrap();
        }
        let api = Arc::new(MatrixApi::default());
        let context = Arc::new(RwLock::new(context));
        let service = DnsService::new(None, "naslos-apps", domains_store, Some(ddns_store))
            .with_test_api(api.clone() as Arc<dyn RecordApi>)
            .with_remote_exposure(context.clone());
        Fixture {
            service,
            api,
            context,
        }
    }

    fn app(level: ExposureLevel, base: &str, subdomain: &str) -> Record {
        Record {
            name: "jellyfin".into(),
            base_domain: base.into(),
            exposure: Exposure {
                subdomain: subdomain.into(),
                tls: true,
                auth: true,
                level,
                local_only: level == ExposureLevel::Local,
                ..Exposure::default()
            },
            ..Record::default()
        }
    }

    #[tokio::test]
    async fn private_level_publishes_only_an_a_record_to_the_netbird_ip_never_a_cname() {
        let fixture = make_fixture(vec![domain("example.test", None)], vec![], active_context());
        let rec = app(ExposureLevel::Private, "example.test", "jellyfin");
        let state = fixture
            .service
            .reconcile(&rec, "example.test")
            .await
            .expect("private record");
        assert_eq!(state.status, "ok");
        assert!(state.owned);
        assert_eq!(state.fqdn, "jellyfin.example.test");
        assert_eq!(state.target, "100.64.7.9");
        assert_eq!(state.provider, "ovh");
        assert_eq!(state.zone, "example.test");
        assert_eq!(state.base_domain, "example.test");
        assert_eq!(
            fixture.api.snapshot(),
            vec![(
                "jellyfin.example.test".to_string(),
                "A".to_string(),
                "100.64.7.9".to_string()
            )]
        );
        let writes = fixture.api.writes();
        assert!(
            writes.iter().any(|w| w.starts_with("CREATE A ")),
            "{writes:?}"
        );
        assert!(
            !writes.iter().any(|w| w.contains("CNAME")),
            "a Private app must never write a CNAME: {writes:?}"
        );

        // A second reconcile is idempotent (no create/update/delete).
        let writes_before = fixture.api.record_writes();
        let again = fixture
            .service
            .reconcile(&rec, "example.test")
            .await
            .unwrap();
        assert_eq!(again.record_id, state.record_id);
        assert_eq!(fixture.api.record_writes(), writes_before);
    }

    #[tokio::test]
    async fn private_level_is_published_only_while_connected_with_ip_and_managed_domain() {
        let fixture = make_fixture(vec![domain("example.test", None)], vec![], active_context());
        let rec = app(ExposureLevel::Private, "example.test", "jellyfin");
        let state = fixture
            .service
            .reconcile(&rec, "example.test")
            .await
            .unwrap();
        let mut with_state = rec.clone();
        with_state.dns = Some(state);

        // Disconnected removes the owned record.
        *fixture.context.write().unwrap() = RemoteExposure {
            connected: false,
            ..active_context()
        };
        assert!(fixture
            .service
            .reconcile(&with_state, "example.test")
            .await
            .is_none());
        assert!(fixture.api.snapshot().is_empty());

        // No NetBird IP or no managed domain also publishes nothing.
        for ctx in [
            RemoteExposure {
                netbird_ip: None,
                ..active_context()
            },
            RemoteExposure {
                managed_domain: None,
                ..active_context()
            },
        ] {
            *fixture.context.write().unwrap() = ctx;
            assert!(fixture
                .service
                .reconcile(
                    &app(ExposureLevel::Private, "example.test", "jellyfin"),
                    "example.test"
                )
                .await
                .is_none());
            assert!(fixture.api.snapshot().is_empty());
        }
    }

    #[tokio::test]
    async fn private_ip_change_updates_the_a_record_and_disconnect_removes_the_owned_record() {
        let fixture = make_fixture(vec![domain("example.test", None)], vec![], active_context());
        let rec = app(ExposureLevel::Private, "example.test", "jellyfin");
        let first = fixture
            .service
            .reconcile(&rec, "example.test")
            .await
            .unwrap();
        let id = fixture.api.id_for("jellyfin.example.test");
        let mut with_state = rec.clone();
        with_state.dns = Some(first.clone());

        *fixture.context.write().unwrap() = RemoteExposure {
            netbird_ip: Some("100.64.7.10".into()),
            ..active_context()
        };
        let updated = fixture
            .service
            .reconcile(&with_state, "example.test")
            .await
            .unwrap();
        assert_eq!(updated.status, "ok");
        assert_eq!(updated.record_id, id);
        assert_eq!(updated.target, "100.64.7.10");
        assert_eq!(
            fixture.api.snapshot(),
            vec![(
                "jellyfin.example.test".to_string(),
                "A".to_string(),
                "100.64.7.10".to_string()
            )]
        );
        assert!(fixture
            .api
            .writes()
            .iter()
            .any(|w| w.starts_with("UPDATE A ")));

        *fixture.context.write().unwrap() = RemoteExposure {
            connected: false,
            netbird_ip: None,
            ..active_context()
        };
        let mut with_updated = with_state;
        with_updated.dns = Some(updated);
        assert!(fixture
            .service
            .reconcile(&with_updated, "example.test")
            .await
            .is_none());
        assert!(fixture.api.snapshot().is_empty());
        assert!(fixture
            .api
            .writes()
            .iter()
            .any(|w| w == &format!("DELETE {id}")));
    }

    #[tokio::test]
    async fn private_level_adopts_matching_a_and_surfaces_conflicts_without_overwriting() {
        let fixture = make_fixture(vec![domain("example.test", None)], vec![], active_context());
        fixture.api.records.lock().unwrap().push((
            "jellyfin.example.test".into(),
            ZoneRecord {
                id: "existing".into(),
                record_type: "A".into(),
                target: "100.64.7.9".into(),
            },
        ));
        let rec = app(ExposureLevel::Private, "example.test", "jellyfin");
        let adopted = fixture
            .service
            .reconcile(&rec, "example.test")
            .await
            .unwrap();
        assert_eq!(adopted.status, "ok");
        assert!(!adopted.owned, "a pre-existing matching A is adopted");
        assert_eq!(adopted.record_id, "existing");
        assert!(fixture.api.record_writes().is_empty());
        assert_eq!(fixture.api.snapshot().len(), 1);

        // Moving to Local must never delete the adopted record.
        let mut local = app(ExposureLevel::Local, "example.test", "jellyfin");
        local.dns = Some(adopted);
        assert!(fixture
            .service
            .reconcile(&local, "example.test")
            .await
            .is_none());
        assert_eq!(
            fixture.api.snapshot(),
            vec![(
                "jellyfin.example.test".to_string(),
                "A".to_string(),
                "100.64.7.9".to_string()
            )]
        );

        // A different unowned A is a conflict, left untouched.
        let conflict = make_fixture(vec![domain("example.test", None)], vec![], active_context());
        conflict.api.records.lock().unwrap().push((
            "jellyfin.example.test".into(),
            ZoneRecord {
                id: "other".into(),
                record_type: "A".into(),
                target: "100.64.7.99".into(),
            },
        ));
        let failed = conflict
            .service
            .reconcile(&rec, "example.test")
            .await
            .unwrap();
        assert_eq!(failed.status, "error");
        assert!(
            failed.error.contains("different A record"),
            "{}",
            failed.error
        );
        assert_eq!(
            conflict.api.snapshot(),
            vec![(
                "jellyfin.example.test".to_string(),
                "A".to_string(),
                "100.64.7.99".to_string()
            )]
        );
        assert!(conflict.api.record_writes().is_empty());

        // Any other record type (for example a CNAME) conflicts too.
        let cname = make_fixture(vec![domain("example.test", None)], vec![], active_context());
        cname.api.records.lock().unwrap().push((
            "jellyfin.example.test".into(),
            ZoneRecord {
                id: "cname".into(),
                record_type: "CNAME".into(),
                target: "elsewhere.example.net".into(),
            },
        ));
        let failed = cname.service.reconcile(&rec, "example.test").await.unwrap();
        assert_eq!(failed.status, "error");
        assert!(
            failed.error.contains("another DNS record"),
            "{}",
            failed.error
        );
        assert_eq!(cname.api.snapshot().len(), 1);
        assert_eq!(cname.api.snapshot()[0].1, "CNAME");
    }

    #[tokio::test]
    async fn level_changes_reconcile_records_and_clean_up_the_old_owned_identity() {
        let fixture = make_fixture(
            vec![domain("example.test", Some("naslos"))],
            vec![ddns_entry()],
            active_context(),
        );

        let public = app(ExposureLevel::Public, "example.test", "jellyfin");
        let public_state = fixture
            .service
            .reconcile(&public, "example.test")
            .await
            .unwrap();
        assert_eq!(public_state.target, "naslos.example.net");
        assert_eq!(
            fixture.api.snapshot(),
            vec![(
                "jellyfin.example.test".to_string(),
                "CNAME".to_string(),
                "naslos.example.net".to_string()
            )]
        );

        // Public -> Private: delete the owned CNAME at the same name first.
        let mut private = app(ExposureLevel::Private, "example.test", "jellyfin");
        private.dns = Some(public_state);
        let private_state = fixture
            .service
            .reconcile(&private, "example.test")
            .await
            .unwrap();
        assert_eq!(private_state.status, "ok");
        assert!(private_state.owned);
        assert_eq!(private_state.target, "100.64.7.9");
        assert_eq!(
            fixture.api.snapshot(),
            vec![(
                "jellyfin.example.test".to_string(),
                "A".to_string(),
                "100.64.7.9".to_string()
            )]
        );
        let writes = fixture.api.record_writes();
        assert!(
            writes.iter().any(|w| w.starts_with("DELETE ")),
            "the old CNAME is deleted: {writes:?}"
        );

        // Private -> Local: remove the owned A record.
        let mut local = app(ExposureLevel::Local, "example.test", "jellyfin");
        local.dns = Some(private_state.clone());
        assert!(fixture
            .service
            .reconcile(&local, "example.test")
            .await
            .is_none());
        assert!(fixture.api.snapshot().is_empty());

        // Private -> Public: delete the owned A record before creating the CNAME.
        let mut private_again = app(ExposureLevel::Private, "example.test", "jellyfin");
        let private_state = fixture
            .service
            .reconcile(&private_again, "example.test")
            .await
            .unwrap();
        private_again.dns = Some(private_state);
        let mut public_again = app(ExposureLevel::Public, "example.test", "jellyfin");
        public_again.dns = private_again.dns;
        let back_to_public = fixture
            .service
            .reconcile(&public_again, "example.test")
            .await
            .unwrap();
        assert_eq!(back_to_public.target, "naslos.example.net");
        assert_eq!(
            fixture.api.snapshot(),
            vec![(
                "jellyfin.example.test".to_string(),
                "CNAME".to_string(),
                "naslos.example.net".to_string()
            )]
        );

        // Idempotent: another Public reconcile writes nothing.
        public_again.dns = Some(back_to_public);
        let writes_before = fixture.api.record_writes();
        fixture
            .service
            .reconcile(&public_again, "example.test")
            .await
            .unwrap();
        assert_eq!(fixture.api.record_writes(), writes_before);
    }

    #[tokio::test]
    async fn private_to_public_cleanup_failure_is_queued_or_preserved_on_collision() {
        // Different host (app domain != managed domain): create the public
        // CNAME and carry the old owned A record in pendingCleanup.
        let fixture = make_fixture(
            vec![
                domain("example.test", None),
                domain("apps.example.test", Some("naslos")),
            ],
            vec![ddns_entry()],
            active_context(),
        );
        let private = app(ExposureLevel::Private, "apps.example.test", "jellyfin");
        let private_state = fixture
            .service
            .reconcile(&private, "apps.example.test")
            .await
            .unwrap();
        assert_eq!(private_state.fqdn, "jellyfin.example.test");

        fixture.api.fail_delete.store(true, Ordering::SeqCst);
        let mut public = app(ExposureLevel::Public, "apps.example.test", "jellyfin");
        public.dns = Some(private_state.clone());
        let public_state = fixture
            .service
            .reconcile(&public, "apps.example.test")
            .await
            .unwrap();
        assert_eq!(public_state.status, "ok");
        assert_eq!(public_state.fqdn, "jellyfin.apps.example.test");
        assert_eq!(public_state.target, "naslos.example.net");
        let pending = public_state
            .pending_cleanup
            .as_deref()
            .expect("old A record pending cleanup");
        assert_eq!(pending.fqdn, "jellyfin.example.test");
        assert_eq!(pending.target, "100.64.7.9");
        assert!(pending.owned);
        assert_eq!(fixture.api.snapshot().len(), 2);

        // Retry succeeds and drops pending cleanup.
        fixture.api.fail_delete.store(false, Ordering::SeqCst);
        public.dns = Some(public_state);
        let retried = fixture
            .service
            .reconcile(&public, "apps.example.test")
            .await
            .unwrap();
        assert!(retried.pending_cleanup.is_none());
        assert_eq!(
            fixture.api.snapshot(),
            vec![(
                "jellyfin.apps.example.test".to_string(),
                "CNAME".to_string(),
                "naslos.example.net".to_string()
            )]
        );

        // Same host: the old owned A must be deleted before a CNAME can be
        // planned, so a delete failure surfaces an error preserving the A and
        // never creates a CNAME.
        let same = make_fixture(
            vec![domain("example.test", Some("naslos"))],
            vec![ddns_entry()],
            active_context(),
        );
        let private = app(ExposureLevel::Private, "example.test", "jellyfin");
        let private_state = same
            .service
            .reconcile(&private, "example.test")
            .await
            .unwrap();
        same.api.fail_delete.store(true, Ordering::SeqCst);
        let mut public = app(ExposureLevel::Public, "example.test", "jellyfin");
        public.dns = Some(private_state.clone());
        let failed = same
            .service
            .reconcile(&public, "example.test")
            .await
            .unwrap();
        assert_eq!(failed.status, "error");
        assert_eq!(failed.fqdn, "jellyfin.example.test");
        assert_eq!(failed.target, "100.64.7.9");
        assert!(failed.owned);
        assert_eq!(same.api.snapshot().len(), 1);
        assert_eq!(same.api.snapshot()[0].1, "A");
        assert!(!same.api.writes().iter().any(|w| w.contains("CNAME")));
    }

    #[tokio::test]
    async fn private_reconcile_before_first_observation_preserves_the_record() {
        let fixture = make_fixture(vec![domain("example.test", None)], vec![], active_context());
        let rec = app(ExposureLevel::Private, "example.test", "jellyfin");
        let state = fixture
            .service
            .reconcile(&rec, "example.test")
            .await
            .unwrap();
        let mut with_state = rec.clone();
        with_state.dns = Some(state.clone());
        *fixture.context.write().unwrap() = RemoteExposure {
            known: false,
            connected: false,
            netbird_ip: None,
            managed_domain: Some("example.test".into()),
        };
        let writes_before = fixture.api.record_writes();
        let preserved = fixture
            .service
            .reconcile(&with_state, "example.test")
            .await
            .unwrap();
        assert_eq!(preserved.record_id, state.record_id);
        assert_eq!(fixture.api.snapshot().len(), 1);
        assert_eq!(fixture.api.record_writes(), writes_before);
    }

    #[tokio::test]
    async fn private_rename_create_failure_preserves_old_record_and_deletes_it_after_success() {
        let fixture = make_fixture(vec![domain("example.test", None)], vec![], active_context());
        let old = app(ExposureLevel::Private, "example.test", "jellyfin");
        let old_state = fixture
            .service
            .reconcile(&old, "example.test")
            .await
            .unwrap();
        assert_eq!(old_state.fqdn, "jellyfin.example.test");
        let old_id = fixture.api.id_for("jellyfin.example.test");

        let mut renamed = app(ExposureLevel::Private, "example.test", "media");
        renamed.dns = Some(old_state);
        fixture.api.fail_create.store(true, Ordering::SeqCst);
        let failed = fixture
            .service
            .reconcile(&renamed, "example.test")
            .await
            .unwrap();
        assert_eq!(failed.status, "error");
        assert_eq!(
            failed.fqdn, "jellyfin.example.test",
            "the old identity survives a failed new create"
        );
        assert_eq!(failed.record_id, old_id);
        assert_eq!(
            fixture.api.snapshot(),
            vec![(
                "jellyfin.example.test".to_string(),
                "A".to_string(),
                "100.64.7.9".to_string()
            )],
            "the old owned record is not deleted before the new record exists"
        );
        assert!(!fixture
            .api
            .writes()
            .iter()
            .any(|w| w.starts_with("DELETE ")));

        fixture.api.fail_create.store(false, Ordering::SeqCst);
        renamed.dns = Some(failed);
        let created = fixture
            .service
            .reconcile(&renamed, "example.test")
            .await
            .unwrap();
        assert_eq!(created.status, "ok");
        assert_eq!(created.fqdn, "media.example.test");
        assert_eq!(
            fixture.api.snapshot(),
            vec![(
                "media.example.test".to_string(),
                "A".to_string(),
                "100.64.7.9".to_string()
            )],
            "the old record is deleted only after the new record exists"
        );
    }

    #[tokio::test]
    async fn same_name_pre_delete_failure_preserves_the_pending_cleanup_chain() {
        let fixture = make_fixture(vec![domain("example.test", None)], vec![], active_context());
        let pending = DnsState {
            fqdn: "old.example.test".into(),
            target: "100.64.7.8".into(),
            provider: "ovh".into(),
            zone: "example.test".into(),
            record_id: "p1".into(),
            owned: true,
            status: "ok".into(),
            base_domain: "example.test".into(),
            ..DnsState::default()
        };
        let previous = DnsState {
            fqdn: "jellyfin.example.test".into(),
            target: "naslos.example.net".into(),
            provider: "ovh".into(),
            zone: "example.test".into(),
            record_id: "c1".into(),
            owned: true,
            status: "ok".into(),
            base_domain: "example.test".into(),
            ..DnsState::default()
        }
        .with_pending_cleanup(vec![pending]);
        fixture.api.fail_delete.store(true, Ordering::SeqCst);
        let mut rec = app(ExposureLevel::Private, "example.test", "jellyfin");
        rec.dns = Some(previous);
        let failed = fixture
            .service
            .reconcile(&rec, "example.test")
            .await
            .unwrap();
        assert_eq!(failed.status, "error");
        let chain = failed.pending_cleanup_list();
        assert_eq!(chain.len(), 1, "queued cleanup chain is preserved");
        assert_eq!(chain[0].fqdn, "old.example.test");
        assert_eq!(chain[0].record_id, "p1");
    }

    #[tokio::test]
    async fn remove_domain_deletes_only_the_live_record_on_the_removed_domain() {
        let fixture = make_fixture(
            vec![
                domain("example.test", None),
                domain("apps.example.test", None),
            ],
            vec![],
            active_context(),
        );
        let mut rec = app(ExposureLevel::Private, "apps.example.test", "jellyfin");
        let state = fixture
            .service
            .reconcile(&rec, "apps.example.test")
            .await
            .unwrap();
        assert_eq!(state.fqdn, "jellyfin.example.test");
        assert_eq!(state.base_domain, "example.test");

        // Removing the app base domain must not touch the live A record on the
        // managed domain.
        rec.dns = Some(state.clone());
        let (next, err) = fixture
            .service
            .remove_domain(&rec, "apps.example.test", "apps.example.test")
            .await;
        assert!(err.is_none());
        let kept = next.expect("live record state preserved");
        assert!(kept.owned);
        assert_eq!(kept.fqdn, "jellyfin.example.test");
        assert_eq!(fixture.api.snapshot().len(), 1);

        // Removing the managed domain deletes it and clears the state.
        rec.dns = Some(kept);
        let (next, err) = fixture
            .service
            .remove_domain(&rec, "example.test", "apps.example.test")
            .await;
        assert!(err.is_none());
        assert!(next.is_none());
        assert!(fixture.api.snapshot().is_empty());
    }

    #[tokio::test]
    async fn remove_domain_handles_pending_entries_without_touching_another_live_domain() {
        let fixture = make_fixture(
            vec![
                domain("example.test", None),
                domain("apps.example.test", None),
            ],
            vec![],
            active_context(),
        );
        fixture.api.records.lock().unwrap().push((
            "old.apps.example.test".into(),
            ZoneRecord {
                id: "old".into(),
                record_type: "A".into(),
                target: "100.64.7.8".into(),
            },
        ));
        fixture.api.records.lock().unwrap().push((
            "jellyfin.example.test".into(),
            ZoneRecord {
                id: "live".into(),
                record_type: "A".into(),
                target: "100.64.7.9".into(),
            },
        ));
        let live = DnsState {
            fqdn: "jellyfin.example.test".into(),
            target: "100.64.7.9".into(),
            provider: "ovh".into(),
            zone: "example.test".into(),
            record_id: "live".into(),
            owned: true,
            status: "ok".into(),
            base_domain: "example.test".into(),
            ..DnsState::default()
        };
        let pending = DnsState {
            fqdn: "old.apps.example.test".into(),
            target: "100.64.7.8".into(),
            provider: "ovh".into(),
            zone: "apps.example.test".into(),
            record_id: "old".into(),
            owned: true,
            status: "ok".into(),
            base_domain: "apps.example.test".into(),
            ..DnsState::default()
        };
        let mut rec = app(ExposureLevel::Private, "apps.example.test", "jellyfin");
        rec.dns = Some(live.with_pending_cleanup(vec![pending]));
        let (next, err) = fixture
            .service
            .remove_domain(&rec, "apps.example.test", "apps.example.test")
            .await;
        assert!(err.is_none());
        let kept = next.expect("live record on another domain kept");
        assert_eq!(kept.fqdn, "jellyfin.example.test");
        assert!(kept.owned);
        assert!(kept.pending_cleanup.is_none());
        assert_eq!(
            fixture.api.snapshot(),
            vec![(
                "jellyfin.example.test".to_string(),
                "A".to_string(),
                "100.64.7.9".to_string()
            )]
        );
    }

    #[tokio::test]
    async fn remove_domain_falls_back_to_the_app_base_for_legacy_empty_state() {
        let fixture = make_fixture(vec![domain("example.test", None)], vec![], active_context());
        fixture.api.records.lock().unwrap().push((
            "nas.example.test".into(),
            ZoneRecord {
                id: "legacy".into(),
                record_type: "A".into(),
                target: "100.64.7.9".into(),
            },
        ));
        let legacy = DnsState {
            fqdn: "nas.example.test".into(),
            target: "100.64.7.9".into(),
            provider: "ovh".into(),
            zone: "example.test".into(),
            record_id: "legacy".into(),
            owned: true,
            status: "ok".into(),
            base_domain: String::new(),
            ..DnsState::default()
        };
        let mut rec = app(ExposureLevel::Private, "example.test", "nas");
        rec.dns = Some(legacy);
        let (next, err) = fixture
            .service
            .remove_domain(&rec, "example.test", "example.test")
            .await;
        assert!(err.is_none());
        assert!(next.is_none());
        assert!(fixture.api.snapshot().is_empty());
    }

    #[tokio::test]
    async fn private_rename_refresh_failure_still_queues_old_record_for_deletion() {
        let fixture = make_fixture(vec![domain("example.test", None)], vec![], active_context());
        let old = app(ExposureLevel::Private, "example.test", "jellyfin");
        let old_state = fixture
            .service
            .reconcile(&old, "example.test")
            .await
            .unwrap();
        let mut renamed = app(ExposureLevel::Private, "example.test", "media");
        renamed.dns = Some(old_state);
        fixture.api.fail_refresh.store(true, Ordering::SeqCst);
        let state = fixture
            .service
            .reconcile(&renamed, "example.test")
            .await
            .unwrap();
        assert_eq!(state.status, "error");
        assert!(state.refresh_pending);
        assert_eq!(state.fqdn, "media.example.test");
        assert_eq!(
            fixture.api.snapshot(),
            vec![(
                "media.example.test".to_string(),
                "A".to_string(),
                "100.64.7.9".to_string()
            )],
            "the new record replaces the old record at a different host"
        );
        let pending = state.pending_cleanup_list();
        assert_eq!(pending.len(), 1, "old record is queued for retry");
        assert_eq!(pending[0].fqdn, "jellyfin.example.test");

        fixture.api.fail_refresh.store(false, Ordering::SeqCst);
        renamed.dns = Some(state);
        let retried = fixture
            .service
            .reconcile(&renamed, "example.test")
            .await
            .unwrap();
        assert_eq!(retried.status, "ok");
        assert!(!retried.refresh_pending);
        assert!(retried.pending_cleanup.is_none());
        assert_eq!(fixture.api.snapshot().len(), 1);
    }

    #[tokio::test]
    async fn foreign_record_reusing_the_old_id_at_a_new_fqdn_is_never_updated() {
        let fixture = make_fixture(vec![domain("example.test", None)], vec![], active_context());
        fixture.api.records.lock().unwrap().extend([
            (
                "jellyfin.example.test".into(),
                ZoneRecord {
                    id: "shared".into(),
                    record_type: "A".into(),
                    target: "100.64.7.9".into(),
                },
            ),
            (
                "media.example.test".into(),
                ZoneRecord {
                    id: "shared".into(),
                    record_type: "A".into(),
                    target: "100.64.7.99".into(),
                },
            ),
        ]);
        let previous = DnsState {
            fqdn: "jellyfin.example.test".into(),
            target: "100.64.7.9".into(),
            provider: "ovh".into(),
            zone: "example.test".into(),
            record_id: "shared".into(),
            owned: true,
            status: "ok".into(),
            base_domain: "example.test".into(),
            ..DnsState::default()
        };
        let mut renamed = app(ExposureLevel::Private, "example.test", "media");
        renamed.dns = Some(previous);
        let state = fixture
            .service
            .reconcile(&renamed, "example.test")
            .await
            .unwrap();
        assert_eq!(state.status, "error");
        assert!(
            state.error.contains("different A record"),
            "{}",
            state.error
        );
        assert_eq!(
            fixture.api.snapshot(),
            vec![
                (
                    "jellyfin.example.test".to_string(),
                    "A".to_string(),
                    "100.64.7.9".to_string()
                ),
                (
                    "media.example.test".to_string(),
                    "A".to_string(),
                    "100.64.7.99".to_string()
                )
            ],
            "the foreign record with a repeated id is left untouched"
        );
        assert!(!fixture
            .api
            .writes()
            .iter()
            .any(|w| w.starts_with("UPDATE") || w.starts_with("DELETE")));
    }

    #[tokio::test]
    async fn remove_domain_clears_state_when_only_a_pending_entry_was_removed() {
        let fixture = make_fixture(
            vec![
                domain("example.test", None),
                domain("apps.example.test", None),
            ],
            vec![],
            active_context(),
        );
        fixture.api.records.lock().unwrap().push((
            "old.apps.example.test".into(),
            ZoneRecord {
                id: "old".into(),
                record_type: "A".into(),
                target: "100.64.7.8".into(),
            },
        ));
        let pending = DnsState {
            fqdn: "old.apps.example.test".into(),
            target: "100.64.7.8".into(),
            provider: "ovh".into(),
            zone: "apps.example.test".into(),
            record_id: "old".into(),
            owned: true,
            status: "ok".into(),
            base_domain: "apps.example.test".into(),
            ..DnsState::default()
        };
        let state = DnsState {
            status: "ok".into(),
            base_domain: "example.test".into(),
            pending_cleanup: Some(Box::new(pending)),
            ..DnsState::default()
        };
        let mut rec = app(ExposureLevel::Private, "apps.example.test", "jellyfin");
        rec.dns = Some(state);
        let (next, err) = fixture
            .service
            .remove_domain(&rec, "apps.example.test", "apps.example.test")
            .await;
        assert!(err.is_none());
        assert!(
            next.is_none(),
            "no live identity and no pending cleanup left clears the state"
        );
        assert!(fixture.api.snapshot().is_empty());
    }

    #[tokio::test]
    async fn public_rename_refresh_failure_keeps_new_identity_and_queues_old() {
        let fixture = make_fixture(
            vec![
                domain("example.test", Some("naslos")),
                domain("apps.example.test", None),
            ],
            vec![ddns_entry()],
            active_context(),
        );
        // Use the same domain for both hosts to exercise a rename at one zone.
        let old = app(ExposureLevel::Public, "example.test", "jellyfin");
        let old_state = fixture
            .service
            .reconcile(&old, "example.test")
            .await
            .unwrap();
        let mut renamed = app(ExposureLevel::Public, "example.test", "media");
        renamed.dns = Some(old_state);
        fixture.api.fail_refresh.store(true, Ordering::SeqCst);
        let state = fixture
            .service
            .reconcile(&renamed, "example.test")
            .await
            .unwrap();
        assert_eq!(state.status, "error");
        assert!(state.refresh_pending);
        assert_eq!(state.fqdn, "media.example.test");
        assert_eq!(state.target, "naslos.example.net");
        assert!(state.owned);
        assert_eq!(
            fixture.api.snapshot(),
            vec![(
                "media.example.test".to_string(),
                "CNAME".to_string(),
                "naslos.example.net".to_string()
            )]
        );
        let pending = state.pending_cleanup_list();
        assert_eq!(pending.len(), 1, "old public record queued");
        assert_eq!(pending[0].fqdn, "jellyfin.example.test");

        fixture.api.fail_refresh.store(false, Ordering::SeqCst);
        renamed.dns = Some(state);
        let retried = fixture
            .service
            .reconcile(&renamed, "example.test")
            .await
            .unwrap();
        assert_eq!(retried.status, "ok");
        assert!(!retried.refresh_pending);
        assert!(retried.pending_cleanup.is_none());
        assert_eq!(fixture.api.snapshot().len(), 1);
    }

    #[tokio::test]
    async fn clear_owned_deletes_the_live_record_and_keeps_failed_cleanup() {
        let fixture = make_fixture(vec![domain("example.test", None)], vec![], active_context());
        let rec = app(ExposureLevel::Private, "example.test", "jellyfin");
        let state = fixture
            .service
            .reconcile(&rec, "example.test")
            .await
            .unwrap();
        let mut with_state = rec.clone();
        with_state.dns = Some(state);
        let (next, err) = fixture.service.clear_owned(&with_state).await;
        assert!(err.is_none());
        assert!(next.is_none());
        assert!(fixture.api.snapshot().is_empty());

        let state = fixture
            .service
            .reconcile(&rec, "example.test")
            .await
            .unwrap();
        with_state.dns = Some(state);
        fixture.api.fail_delete.store(true, Ordering::SeqCst);
        let (next, err) = fixture.service.clear_owned(&with_state).await;
        assert!(err.is_some());
        let kept = next.expect("state preserved on failed delete");
        assert_eq!(kept.status, "error");
        assert!(kept.owned);
        assert_eq!(fixture.api.snapshot().len(), 1);
    }

    #[tokio::test]
    async fn remove_domain_preserves_an_adopted_live_identity_on_another_domain() {
        let fixture = make_fixture(
            vec![
                domain("example.test", None),
                domain("apps.example.test", None),
            ],
            vec![],
            active_context(),
        );
        fixture.api.records.lock().unwrap().extend([
            (
                "jellyfin.example.test".into(),
                ZoneRecord {
                    id: "adopted".into(),
                    record_type: "A".into(),
                    target: "100.64.7.9".into(),
                },
            ),
            (
                "old.apps.example.test".into(),
                ZoneRecord {
                    id: "old".into(),
                    record_type: "A".into(),
                    target: "100.64.7.8".into(),
                },
            ),
        ]);
        let live_adopted = DnsState {
            fqdn: "jellyfin.example.test".into(),
            target: "100.64.7.9".into(),
            provider: "ovh".into(),
            zone: "example.test".into(),
            record_id: "adopted".into(),
            owned: false,
            status: "ok".into(),
            base_domain: "example.test".into(),
            ..DnsState::default()
        };
        let pending = DnsState {
            fqdn: "old.apps.example.test".into(),
            target: "100.64.7.8".into(),
            provider: "ovh".into(),
            zone: "apps.example.test".into(),
            record_id: "old".into(),
            owned: true,
            status: "ok".into(),
            base_domain: "apps.example.test".into(),
            ..DnsState::default()
        };
        let mut rec = app(ExposureLevel::Private, "apps.example.test", "jellyfin");
        rec.dns = Some(live_adopted.with_pending_cleanup(vec![pending]));
        let (next, err) = fixture
            .service
            .remove_domain(&rec, "apps.example.test", "apps.example.test")
            .await;
        assert!(err.is_none());
        let kept = next.expect("adopted live identity on another domain kept");
        assert!(!kept.owned);
        assert_eq!(kept.record_id, "adopted");
        assert_eq!(kept.fqdn, "jellyfin.example.test");
        assert!(kept.pending_cleanup.is_none());
        assert_eq!(
            fixture.api.snapshot(),
            vec![(
                "jellyfin.example.test".to_string(),
                "A".to_string(),
                "100.64.7.9".to_string()
            )]
        );
    }

    #[tokio::test]
    async fn public_adoption_does_not_inherit_previous_refresh_pending() {
        let fixture = make_fixture(
            vec![domain("example.test", Some("naslos"))],
            vec![ddns_entry()],
            active_context(),
        );
        fixture.api.records.lock().unwrap().push((
            "media.example.test".into(),
            ZoneRecord {
                id: "existing".into(),
                record_type: "CNAME".into(),
                target: "naslos.example.net".into(),
            },
        ));
        let previous = DnsState {
            fqdn: "media.example.test".into(),
            target: "naslos.example.net".into(),
            provider: "ovh".into(),
            zone: "example.test".into(),
            record_id: "old-adopted".into(),
            owned: false,
            status: "error".into(),
            refresh_pending: true,
            base_domain: "example.test".into(),
            ..DnsState::default()
        };
        let mut rec = app(ExposureLevel::Public, "example.test", "media");
        rec.dns = Some(previous);
        fixture.api.fail_refresh.store(true, Ordering::SeqCst);
        let state = fixture
            .service
            .reconcile(&rec, "example.test")
            .await
            .unwrap();
        assert_eq!(state.status, "ok");
        assert!(!state.owned);
        assert_eq!(state.record_id, "existing");
        assert!(!state.refresh_pending);
        assert!(!fixture
            .api
            .writes()
            .iter()
            .any(|w| w.starts_with("REFRESH")));
        assert!(!fixture
            .api
            .writes()
            .iter()
            .any(|w| w.starts_with("CREATE") || w.starts_with("UPDATE")));
    }

    #[tokio::test]
    async fn retry_cleanup_preserves_an_adopted_live_record() {
        let fixture = make_fixture(vec![domain("example.test", None)], vec![], active_context());
        fixture.api.records.lock().unwrap().push((
            "jellyfin.example.test".into(),
            ZoneRecord {
                id: "adopted".into(),
                record_type: "A".into(),
                target: "100.64.7.9".into(),
            },
        ));
        let state = DnsState {
            fqdn: "jellyfin.example.test".into(),
            target: "100.64.7.9".into(),
            provider: "ovh".into(),
            zone: "example.test".into(),
            record_id: "adopted".into(),
            owned: false,
            status: "ok".into(),
            base_domain: "example.test".into(),
            updated_at: Some(chrono::Utc::now()),
            ..DnsState::default()
        };
        let mut rec = app(ExposureLevel::Private, "example.test", "jellyfin");
        rec.dns = Some(state.clone());
        let (next, err) = fixture.service.retry_cleanup(&rec).await;
        assert!(err.is_none());
        assert_eq!(
            next.as_ref(),
            Some(&state),
            "a locked cleanup retry must preserve the adopted identity and status"
        );
        assert!(fixture.api.writes().is_empty());
    }

    #[tokio::test]
    async fn retry_cleanup_clears_stale_error_after_pending_cleanup_succeeds() {
        let fixture = make_fixture(vec![domain("example.test", None)], vec![], active_context());
        fixture.api.records.lock().unwrap().extend([
            (
                "jellyfin.example.test".into(),
                ZoneRecord {
                    id: "live".into(),
                    record_type: "A".into(),
                    target: "100.64.7.9".into(),
                },
            ),
            (
                "old.example.test".into(),
                ZoneRecord {
                    id: "old".into(),
                    record_type: "A".into(),
                    target: "100.64.7.8".into(),
                },
            ),
        ]);
        let live = DnsState {
            fqdn: "jellyfin.example.test".into(),
            target: "100.64.7.9".into(),
            provider: "ovh".into(),
            zone: "example.test".into(),
            record_id: "live".into(),
            owned: true,
            status: "ok".into(),
            base_domain: "example.test".into(),
            ..DnsState::default()
        };
        let pending = DnsState {
            fqdn: "old.example.test".into(),
            target: "100.64.7.8".into(),
            provider: "ovh".into(),
            zone: "example.test".into(),
            record_id: "old".into(),
            owned: true,
            status: "ok".into(),
            base_domain: "example.test".into(),
            ..DnsState::default()
        };
        let mut rec = app(ExposureLevel::Private, "example.test", "jellyfin");
        rec.dns = Some(live.with_pending_cleanup(vec![pending]));
        fixture.api.fail_delete.store(true, Ordering::SeqCst);
        let (first, err) = fixture.service.retry_cleanup(&rec).await;
        assert!(err.is_some());
        let mut first = first.expect("live state kept on failed cleanup");
        assert_eq!(first.status, "error");
        assert!(first.error.contains("delete failed"), "{}", first.error);
        assert_eq!(first.record_id, "live");
        assert!(first.owned);
        assert!(!first.refresh_pending);
        assert_eq!(first.pending_cleanup_list().len(), 1);

        let stale = chrono::Utc::now() - chrono::Duration::seconds(60);
        first.updated_at = Some(stale);
        rec.dns = Some(first);
        fixture.api.fail_delete.store(false, Ordering::SeqCst);
        let (second, err) = fixture.service.retry_cleanup(&rec).await;
        assert!(err.is_none());
        let second = second.expect("live state kept after cleanup");
        assert_eq!(second.status, "ok");
        assert!(second.error.is_empty());
        assert_eq!(second.record_id, "live");
        assert!(second.owned);
        assert!(second.pending_cleanup.is_none());
        assert!(second.updated_at.expect("cleanup timestamp") > stale);
        assert!(fixture.api.writes().iter().any(|w| w == "DELETE old"));
        assert!(fixture
            .api
            .snapshot()
            .iter()
            .any(|(fqdn, _, _)| fqdn == "jellyfin.example.test"));
    }

    #[tokio::test]
    async fn locked_pending_refresh_failure_keeps_identity_for_unlock_reconcile() {
        let fixture = make_fixture(vec![domain("example.test", None)], vec![], active_context());
        let mut rec = app(ExposureLevel::Private, "example.test", "jellyfin");
        let live = fixture
            .service
            .reconcile(&rec, "example.test")
            .await
            .unwrap();
        let live_id = live.record_id.clone();
        fixture.api.records.lock().unwrap().push((
            "old.example.test".into(),
            ZoneRecord {
                id: "old".into(),
                record_type: "A".into(),
                target: "100.64.7.8".into(),
            },
        ));
        let pending = DnsState {
            fqdn: "old.example.test".into(),
            target: "100.64.7.8".into(),
            provider: "ovh".into(),
            zone: "example.test".into(),
            record_id: "old".into(),
            owned: true,
            status: "ok".into(),
            base_domain: "example.test".into(),
            ..DnsState::default()
        };
        rec.dns = Some(live.with_pending_cleanup(vec![pending]));
        fixture.api.fail_refresh.store(true, Ordering::SeqCst);

        // The locked/connected gate only retries cleanup/refresh.
        let (failed, err) = fixture.service.retry_cleanup(&rec).await;
        assert!(err.is_some());
        let failed = failed.expect("live state kept while locked");
        assert_eq!(failed.status, "error");
        let queued = failed.pending_cleanup_list();
        assert_eq!(queued.len(), 1);
        assert!(
            queued[0].owned && queued[0].record_id == "old",
            "pending cleanup must keep its saved identity after a refresh failure: {queued:?}"
        );
        assert!(!fixture
            .api
            .snapshot()
            .iter()
            .any(|(fqdn, _, _)| fqdn == "old.example.test"));
        let refreshes_before = fixture
            .api
            .writes()
            .iter()
            .filter(|w| w.starts_with("REFRESH"))
            .count();

        // Unlocking runs the normal reconcile path, which must still retry the
        // pending delete/refresh instead of dropping the queued entry.
        fixture.api.fail_refresh.store(false, Ordering::SeqCst);
        rec.dns = Some(failed);
        let unlocked = fixture
            .service
            .reconcile(&rec, "example.test")
            .await
            .unwrap();
        assert_eq!(unlocked.status, "ok");
        assert_eq!(unlocked.record_id, live_id);
        assert!(unlocked.pending_cleanup.is_none());
        assert_eq!(
            fixture.api.snapshot(),
            vec![(
                "jellyfin.example.test".to_string(),
                "A".to_string(),
                "100.64.7.9".to_string()
            )]
        );
        assert!(
            fixture
                .api
                .writes()
                .iter()
                .filter(|w| w.starts_with("REFRESH"))
                .count()
                > refreshes_before,
            "unlock must retry the pending refresh"
        );
        assert!(fixture.api.writes().iter().any(|w| w == "DELETE old"));
    }

    #[tokio::test]
    async fn delete_succeeded_refresh_failure_retries_refresh_without_second_delete() {
        let fixture = make_fixture(vec![domain("example.test", None)], vec![], active_context());
        let rec = app(ExposureLevel::Private, "example.test", "jellyfin");
        let state = fixture
            .service
            .reconcile(&rec, "example.test")
            .await
            .unwrap();
        let mut local = app(ExposureLevel::Local, "example.test", "jellyfin");
        local.dns = Some(state);
        fixture.api.fail_refresh.store(true, Ordering::SeqCst);
        let first = fixture
            .service
            .reconcile(&local, "example.test")
            .await
            .unwrap();
        assert_eq!(first.status, "error");
        assert!(!first.owned);
        assert!(first.record_id.is_empty());
        assert!(first.refresh_pending);
        assert!(fixture.api.snapshot().is_empty());
        assert_eq!(
            fixture
                .api
                .writes()
                .iter()
                .filter(|w| w.starts_with("DELETE"))
                .count(),
            1
        );
        let refreshes_after_first = fixture
            .api
            .writes()
            .iter()
            .filter(|w| w.starts_with("REFRESH"))
            .count();

        local.dns = Some(first);
        let second = fixture
            .service
            .reconcile(&local, "example.test")
            .await
            .unwrap();
        assert!(second.refresh_pending);
        assert_eq!(
            fixture
                .api
                .writes()
                .iter()
                .filter(|w| w.starts_with("DELETE"))
                .count(),
            1,
            "retrying the failed refresh must not delete again"
        );
        let refreshes_after_second = fixture
            .api
            .writes()
            .iter()
            .filter(|w| w.starts_with("REFRESH"))
            .count();
        assert_eq!(refreshes_after_second, refreshes_after_first + 1);

        fixture.api.fail_refresh.store(false, Ordering::SeqCst);
        local.dns = Some(second);
        assert!(fixture
            .service
            .reconcile(&local, "example.test")
            .await
            .is_none());
        assert_eq!(
            fixture
                .api
                .writes()
                .iter()
                .filter(|w| w.starts_with("DELETE"))
                .count(),
            1
        );
        assert!(
            fixture
                .api
                .writes()
                .iter()
                .filter(|w| w.starts_with("REFRESH"))
                .count()
                > refreshes_after_second
        );
    }

    #[tokio::test]
    async fn remove_domain_retries_refresh_pending_state_and_clears_on_success() {
        let fixture = make_fixture(vec![domain("example.test", None)], vec![], active_context());
        let rec = app(ExposureLevel::Private, "example.test", "jellyfin");
        let state = fixture
            .service
            .reconcile(&rec, "example.test")
            .await
            .unwrap();
        let mut local = app(ExposureLevel::Local, "example.test", "jellyfin");
        local.dns = Some(state);
        fixture.api.fail_refresh.store(true, Ordering::SeqCst);
        let pending = fixture
            .service
            .reconcile(&local, "example.test")
            .await
            .unwrap();
        assert!(pending.refresh_pending);
        assert!(!pending.owned);
        assert_eq!(
            fixture
                .api
                .writes()
                .iter()
                .filter(|w| w.starts_with("DELETE"))
                .count(),
            1
        );

        let mut removal = app(ExposureLevel::Private, "example.test", "jellyfin");
        removal.dns = Some(pending);
        let (next, err) = fixture
            .service
            .remove_domain(&removal, "example.test", "example.test")
            .await;
        assert!(err.is_some(), "failed refresh must abort the removal");
        let kept = next.expect("refresh-pending state retained");
        assert!(kept.refresh_pending);
        assert_eq!(
            fixture
                .api
                .writes()
                .iter()
                .filter(|w| w.starts_with("DELETE"))
                .count(),
            1,
            "remove_domain must not delete again"
        );

        fixture.api.fail_refresh.store(false, Ordering::SeqCst);
        removal.dns = Some(kept);
        let (next, err) = fixture
            .service
            .remove_domain(&removal, "example.test", "example.test")
            .await;
        assert!(err.is_none());
        assert!(next.is_none(), "recovered refresh clears the state");
        assert_eq!(
            fixture
                .api
                .writes()
                .iter()
                .filter(|w| w.starts_with("DELETE"))
                .count(),
            1
        );
    }
    #[tokio::test]
    async fn public_share_cname_follows_public_app_records_with_fr_dns_09_rules() {
        let fixture = make_fixture(
            vec![domain("example.test", Some("naslos"))],
            vec![ddns_entry()],
            active_context(),
        );
        let state = <DnsService as ManagementDns>::reconcile_public_cname(
            &fixture.service,
            "example.test",
            "share.example.test",
            None,
        )
        .await
        .unwrap();
        assert_eq!(state.status, "ok");
        assert!(state.owned);
        assert_eq!(state.fqdn, "share.example.test");
        assert_eq!(state.target, "naslos.example.net");
        assert_eq!(
            fixture.api.snapshot(),
            vec![(
                "share.example.test".to_string(),
                "CNAME".to_string(),
                "naslos.example.net".to_string()
            )]
        );

        // A foreign CNAME is a conflict and is never overwritten.
        let conflict = make_fixture(
            vec![domain("example.test", Some("naslos"))],
            vec![ddns_entry()],
            active_context(),
        );
        conflict.api.records.lock().unwrap().push((
            "share.example.test".into(),
            ZoneRecord {
                id: "foreign".into(),
                record_type: "CNAME".into(),
                target: "elsewhere.example.net".into(),
            },
        ));
        let failed = <DnsService as ManagementDns>::reconcile_public_cname(
            &conflict.service,
            "example.test",
            "share.example.test",
            None,
        )
        .await
        .unwrap();
        assert_eq!(failed.status, "error");
        assert_eq!(conflict.api.snapshot()[0].2, "elsewhere.example.net");

        // Deleting the owned record removes it.
        let mut owned = state;
        <DnsService as ManagementDns>::delete_public_cname(&fixture.service, &mut owned)
            .await
            .unwrap();
        assert!(!owned.owned);
        assert!(fixture.api.snapshot().is_empty());

        // Deleting on a foreign/conflict record leaves it intact.
        let mut foreign_state = failed;
        <DnsService as ManagementDns>::delete_public_cname(&conflict.service, &mut foreign_state)
            .await
            .unwrap();
        assert_eq!(
            conflict.api.snapshot()[0].2,
            "elsewhere.example.net",
            "a foreign CNAME must never be deleted"
        );

        // An existing exact-target CNAME is adopted (owned=false); deleting an
        // adopted record also leaves the third-party record intact.
        let adopted_fixture = make_fixture(
            vec![domain("example.test", Some("naslos"))],
            vec![ddns_entry()],
            active_context(),
        );
        adopted_fixture.api.records.lock().unwrap().push((
            "share.example.test".into(),
            ZoneRecord {
                id: "adopted-id".into(),
                record_type: "CNAME".into(),
                target: "naslos.example.net".into(),
            },
        ));
        let mut adopted = <DnsService as ManagementDns>::reconcile_public_cname(
            &adopted_fixture.service,
            "example.test",
            "share.example.test",
            None,
        )
        .await
        .unwrap();
        assert!(!adopted.owned, "an existing matching record is adopted");
        assert_eq!(adopted.status, "ok");
        <DnsService as ManagementDns>::delete_public_cname(&adopted_fixture.service, &mut adopted)
            .await
            .unwrap();
        assert_eq!(
            adopted_fixture.api.snapshot()[0].2,
            "naslos.example.net",
            "an adopted CNAME must never be deleted"
        );
    }
}
