//! The Naslos app catalog (port of `api/internal/catalog`).
//!
//! Each app is a chart directory with a sibling `naslos-app.yaml` install
//! config; user-added repositories override the official repository on name
//! collision.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

use crate::chartsrepo::{is_dns1123_label, DEFAULT_CHANNEL};

const RELEASE_NAME_TEMPLATE: &str = "{{ .Release.Name }}";
const MANIFEST_FILE: &str = "naslos-app.yaml";
const CHART_FILE: &str = "Chart.yaml";

/// A catalog entry for an installable app.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct App {
    pub name: String,
    #[serde(rename = "displayName")]
    pub display_name: String,
    pub description: String,
    pub category: String,
    pub icon: String,
    #[serde(default, rename = "iconUrl")]
    pub icon_url: String,
    pub version: String,
    pub chart: String,
    pub repository: String,
    #[serde(default)]
    pub schema: serde_json::Value,
    #[serde(rename = "defaultValues")]
    pub default_values: serde_json::Value,
    #[serde(default)]
    pub ports: Vec<i64>,
    pub website: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub source: String,
    pub channel: String,
    #[serde(default)]
    pub channels: Vec<String>,
    #[serde(rename = "chartPath")]
    pub chart_path: String,
    #[serde(default)]
    pub services: Vec<Service>,
    #[serde(default)]
    pub exposure: ExposureDefaults,
    #[serde(default, skip_serializing_if = "is_false")]
    pub privileged: bool,
    /// Chart capabilities the API may rely on (e.g. `env`).
    #[serde(default)]
    pub capabilities: Vec<String>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// A route target declared by an app manifest.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Service {
    pub name: String,
    pub port: i64,
    #[serde(default)]
    pub scheme: String,
}

/// The exposure toggles shown by the install UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExposureDefaults {
    #[serde(default)]
    pub subdomain: String,
    #[serde(default)]
    pub tls: bool,
    #[serde(default)]
    pub auth: bool,
    /// D9 exposure level a manifest recommends for new installs. Only
    /// `private` seeds the Easy default; `local`/`public` still default to
    /// Local there (FR-EASY-22).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<crate::apps::ExposureLevel>,
    /// Capability list of exposure levels the API supports (FR-NB-13). The
    /// Easy Apps seam reads `levels` to enable Private.
    #[serde(default = "supported_levels")]
    pub levels: Vec<crate::apps::ExposureLevel>,
    #[serde(default, rename = "localOnly")]
    pub local_only: bool,
    /// Path prefixes that require Authelia even when the app itself is public.
    /// `PathPrefix` semantics: `/preferences` also covers `/preferences/...`.
    #[serde(
        default,
        rename = "protectedPaths",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub protected_paths: Vec<String>,
    /// Outbound Internet access. On unless the manifest opts out: most apps
    /// (search engines, indexers, updaters, API clients) need it, and the
    /// namespace NetworkPolicy is the enforcement point.
    #[serde(default = "default_true")]
    pub internet: bool,
    /// Other installed app release names this app may initiate connections to.
    /// Cross-app traffic is denied by default unless explicitly listed here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<String>,
}

fn default_true() -> bool {
    true
}

fn supported_levels() -> Vec<crate::apps::ExposureLevel> {
    vec![
        crate::apps::ExposureLevel::Local,
        crate::apps::ExposureLevel::Private,
        crate::apps::ExposureLevel::Public,
    ]
}

impl Default for ExposureDefaults {
    fn default() -> Self {
        Self {
            subdomain: String::new(),
            tls: false,
            auth: false,
            level: None,
            levels: supported_levels(),
            local_only: false,
            protected_paths: Vec::new(),
            internet: true,
            peers: Vec::new(),
        }
    }
}

/// The catalog index response.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CatalogEntry {
    pub name: String,
    #[serde(rename = "displayName")]
    pub display_name: String,
    pub description: String,
    pub category: String,
    pub icon: String,
    #[serde(default, rename = "iconUrl")]
    pub icon_url: String,
    pub version: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub source: String,
    pub channel: String,
    #[serde(default)]
    pub channels: Vec<String>,
    #[serde(rename = "chartPath")]
    pub chart_path: String,
}

/// One repository/channel working tree to scan.
#[derive(Debug, Clone, Default)]
pub struct SourceRef {
    pub name: String,
    pub display_name: String,
    pub channel: String,
    pub dir: String,
    pub official: bool,
}

/// The parsed `naslos-app.yaml`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    #[serde(default)]
    name: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    category: String,
    #[serde(default)]
    icon: String,
    #[serde(default)]
    website: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    schema: Option<serde_yaml::Value>,
    #[serde(default)]
    default_values: Option<serde_json::Value>,
    #[serde(default)]
    services: Vec<Service>,
    #[serde(default)]
    exposure: ExposureDefaults,
    #[serde(default)]
    privileged: bool,
    #[serde(default)]
    capabilities: Vec<String>,
}

#[derive(Clone)]
struct Candidate {
    app: App,
    ref_: SourceRef,
}

/// An immutable snapshot of apps from a set of repositories.
#[derive(Default)]
pub struct Catalog {
    apps: HashMap<String, App>,
    /// Every candidate keyed by its exact `(source, channel, name)`. An
    /// installed app is upgraded from the source/channel it was confirmed
    /// with, never from whichever source happens to win the name now (R-051).
    pinned: HashMap<(String, String, String), App>,
}

impl Catalog {
    /// Scan every source/channel working tree and merge them into a catalog.
    pub fn load(refs: &[SourceRef]) -> Self {
        let mut by_name: HashMap<String, Vec<Candidate>> = HashMap::new();
        for ref_ in refs {
            for cand in scan_ref(ref_) {
                by_name.entry(cand.app.name.clone()).or_default().push(cand);
            }
        }

        let mut apps = HashMap::new();
        let mut pinned = HashMap::new();
        for (name, candidates) in by_name {
            for candidate in &candidates {
                pinned.insert(
                    (
                        candidate.ref_.name.clone(),
                        candidate.ref_.channel.clone(),
                        name.clone(),
                    ),
                    candidate.app.clone(),
                );
            }
            let winner = pick_winner(&candidates);
            let mut app = winner.app.clone();

            let mut channels: Vec<String> = Vec::new();
            let mut seen = std::collections::HashSet::new();
            for cand in &candidates {
                if cand.ref_.name != winner.ref_.name {
                    continue;
                }
                if !seen.insert(cand.ref_.channel.clone()) {
                    continue;
                }
                channels.push(cand.ref_.channel.clone());
            }
            channels.sort();
            app.channels = channels;

            apps.insert(name, app);
        }
        Self { apps, pinned }
    }

    /// One app pinned to the exact source and channel the operator confirmed.
    pub fn get_pinned(&self, name: &str, source: &str, channel: &str) -> Result<App, String> {
        if source.trim().is_empty() {
            return Err(format!("app {name:?} has no source to resolve"));
        }
        let channel = if channel.trim().is_empty() {
            DEFAULT_CHANNEL
        } else {
            channel.trim()
        };
        self.pinned
            .get(&(source.to_string(), channel.to_string(), name.to_string()))
            .cloned()
            .ok_or_else(|| {
                format!("app {name:?} is not offered by source {source:?} channel {channel:?}")
            })
    }

    /// One app from a source, preferring `channel` and falling back to the
    /// source's Prod candidate when no channel was pinned.
    pub fn get_from_source(&self, name: &str, source: &str, channel: &str) -> Result<App, String> {
        if !channel.trim().is_empty() {
            return self.get_pinned(name, source, channel);
        }
        if let Ok(app) = self.get_pinned(name, source, DEFAULT_CHANNEL) {
            return Ok(app);
        }
        let mut candidates: Vec<&App> = self
            .pinned
            .iter()
            .filter(|((candidate_source, _, candidate_name), _)| {
                candidate_source == source && candidate_name == name
            })
            .map(|(_, app)| app)
            .collect();
        candidates.sort_by(|a, b| a.channel.cmp(&b.channel));
        candidates
            .first()
            .map(|app| (*app).clone())
            .ok_or_else(|| format!("app {name:?} is not offered by source {source:?}"))
    }

    /// All catalog entries as a summary list, sorted by name.
    pub fn list(&self) -> Vec<CatalogEntry> {
        let mut entries: Vec<CatalogEntry> = self
            .apps
            .values()
            .map(|app| CatalogEntry {
                name: app.name.clone(),
                display_name: app.display_name.clone(),
                description: app.description.clone(),
                category: app.category.clone(),
                icon: app.icon.clone(),
                icon_url: app.icon_url.clone(),
                version: app.version.clone(),
                tags: app.tags.clone(),
                source: app.source.clone(),
                channel: app.channel.clone(),
                channels: app.channels.clone(),
                chart_path: app.chart_path.clone(),
            })
            .collect();
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        entries
    }

    /// A full app definition by name (a deep copy).
    pub fn get(&self, name: &str) -> Result<App, String> {
        self.apps
            .get(name)
            .cloned()
            .ok_or_else(|| format!("app {name:?} not found in catalog"))
    }

    pub fn has(&self, name: &str) -> bool {
        self.apps.contains_key(name)
    }

    pub fn schema(&self, name: &str) -> Result<serde_json::Value, String> {
        Ok(self.get(name)?.schema)
    }

    pub fn default_values(&self, name: &str) -> Result<serde_json::Value, String> {
        Ok(self.get(name)?.default_values)
    }
}

/// User-over-official precedence, then Prod, then alphabetical.
fn pick_winner(candidates: &[Candidate]) -> Candidate {
    let official: Vec<&Candidate> = candidates.iter().filter(|c| c.ref_.official).collect();
    let user: Vec<&Candidate> = candidates.iter().filter(|c| !c.ref_.official).collect();
    let mut pool = if user.is_empty() { official } else { user };
    pool.sort_by(|a, b| {
        let (ri, rj) = (&a.ref_, &b.ref_);
        if ri.name != rj.name {
            return ri.name.cmp(&rj.name);
        }
        if ri.channel == DEFAULT_CHANNEL {
            return std::cmp::Ordering::Less;
        }
        if rj.channel == DEFAULT_CHANNEL {
            return std::cmp::Ordering::Greater;
        }
        ri.channel.cmp(&rj.channel)
    });
    (*pool[0]).clone()
}

fn scan_ref(ref_: &SourceRef) -> Vec<Candidate> {
    let Ok(entries) = std::fs::read_dir(Path::new(&ref_.dir).join("apps")) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let folder = entry.file_name().to_string_lossy().into_owned();
        if let Ok(app) = load_app(ref_, &folder) {
            out.push(Candidate {
                app,
                ref_: ref_.clone(),
            });
        }
    }
    out
}

fn load_app(ref_: &SourceRef, folder: &str) -> Result<App, String> {
    let data = std::fs::read(
        Path::new(&ref_.dir)
            .join("apps")
            .join(folder)
            .join(MANIFEST_FILE),
    )
    .map_err(|e| format!("reading {MANIFEST_FILE}: {e}"))?;
    let m: Manifest =
        serde_yaml::from_slice(&data).map_err(|e| format!("parsing {MANIFEST_FILE}: {e}"))?;
    validate_manifest(&m, folder)?;

    let schema = match &m.schema {
        Some(s) => {
            let mut schema = serde_json::to_value(s)
                .map_err(|e| format!("encoding schema for {:?}: {e}", m.name))?;
            enforce_schema_whitelist(&mut schema, true);
            schema
        }
        None => serde_json::Value::Null,
    };

    let mut app = App {
        name: m.name.clone(),
        display_name: display_or(&m.display_name, &m.name),
        description: m.description.clone(),
        category: m.category.clone(),
        icon: m.icon.clone(),
        website: m.website.clone(),
        version: m.version.clone(),
        tags: normalize_list(&m.tags),
        default_values: m.default_values.clone().unwrap_or(serde_json::Value::Null),
        services: normalize_services(&m.services),
        exposure: m.exposure.clone(),
        privileged: m.privileged,
        capabilities: normalize_list(&m.capabilities),
        repository: ref_.name.clone(),
        source: ref_.name.clone(),
        channel: ref_.channel.clone(),
        chart_path: format!("apps/{folder}"),
        chart: folder.to_string(),
        schema,
        ..Default::default()
    };
    if let Some(meta) = read_chart_meta(&Path::new(&ref_.dir).join("apps").join(folder)) {
        if !meta.version.is_empty() {
            app.version = meta.version;
        }
        if !meta.icon.is_empty() {
            app.icon_url = meta.icon;
        }
    }
    app.ports = service_ports(&app.services);
    Ok(app)
}

/// Catalog schemas are the whitelist of client-settable Helm values. A schema
/// that omits `additionalProperties` still accepts arbitrary keys under the
/// JSON Schema default, so every object node that declares `properties` is
/// hardened to reject them (SEC-2026-D7, S-1). Chart and catalog defaults are
/// trusted and are not routed through this whitelist.
fn enforce_schema_whitelist(schema: &mut serde_json::Value, inject: bool) {
    match schema {
        serde_json::Value::Object(map) => {
            // A composed node's properties can live in `$ref`/`allOf`/`anyOf`/
            // `oneOf`; forcing `additionalProperties: false` there would make
            // the validator reject sibling properties. Client values are still
            // whitelisted by `sanitize_client_values`, which resolves the same
            // composition.
            let composed = map.get("$ref").is_some()
                || ["allOf", "anyOf", "oneOf"].iter().any(|key| {
                    map.get(*key)
                        .and_then(|b| b.as_array())
                        .is_some_and(|b| !b.is_empty())
                });
            if inject && !composed && map.get("properties").is_some_and(|p| p.is_object()) {
                // An explicit map-typed schema is the per-key whitelist for
                // dynamic fields; only absent/true needs hardening. Forcing
                // `false` here would silently drop a supported map field.
                let map_typed = matches!(
                    map.get("additionalProperties"),
                    Some(serde_json::Value::Object(_))
                );
                if !map_typed {
                    map.insert(
                        "additionalProperties".to_string(),
                        serde_json::Value::Bool(false),
                    );
                }
            }
            for key in ["properties", "patternProperties", "$defs", "definitions"] {
                if let Some(serde_json::Value::Object(children)) = map.get_mut(key) {
                    for child in children.values_mut() {
                        enforce_schema_whitelist(child, true);
                    }
                }
            }
            if let Some(items) = map.get_mut("items") {
                enforce_schema_whitelist(items, true);
            }
            for key in ["allOf", "anyOf", "oneOf"] {
                if let Some(serde_json::Value::Array(items)) = map.get_mut(key) {
                    for item in items {
                        // A branch-level `false` would reject properties that
                        // sibling branches or the parent declare.
                        enforce_schema_whitelist(item, false);
                    }
                }
            }
            if let Some(additional) = map.get_mut("additionalProperties") {
                enforce_schema_whitelist(additional, true);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                enforce_schema_whitelist(item, inject);
            }
        }
        _ => {}
    }
}

fn read_chart_meta(dir: &Path) -> Option<ChartMeta> {
    let data = std::fs::read(dir.join(CHART_FILE)).ok()?;
    serde_yaml::from_slice::<ChartMeta>(&data).ok()
}

#[derive(Debug, Default, Deserialize)]
struct ChartMeta {
    #[serde(default)]
    version: String,
    #[serde(default)]
    icon: String,
}

fn validate_manifest(m: &Manifest, folder: &str) -> Result<(), String> {
    if m.name.is_empty() {
        return Err("app manifest is missing name".to_string());
    }
    if m.name != folder {
        return Err(format!(
            "app name {:?} does not match folder {folder:?}",
            m.name
        ));
    }
    if !is_dns1123_label(&m.name) {
        return Err(format!(
            "app name {:?} must be a lowercase DNS-1123 label",
            m.name
        ));
    }
    for svc in &m.services {
        if svc.port <= 0 || svc.port > 65535 {
            return Err(format!(
                "app {:?} service {:?} has invalid port {}",
                m.name, svc.name, svc.port
            ));
        }
        if !svc.scheme.is_empty() && svc.scheme != "http" && svc.scheme != "https" {
            return Err(format!(
                "app {:?} service {:?} has invalid scheme {:?}",
                m.name, svc.name, svc.scheme
            ));
        }
        if !valid_service_name_template(&svc.name) {
            return Err(format!(
                "app {:?} service name {:?} may only be a literal or {{ .Release.Name }}",
                m.name, svc.name
            ));
        }
    }
    Ok(())
}

/// Templating is limited to the release name.
fn valid_service_name_template(name: &str) -> bool {
    let name = name.trim();
    if name.is_empty() {
        return false;
    }
    if !name.contains("{{") {
        return is_dns1123_label(name);
    }
    let remainder = name.replace(RELEASE_NAME_TEMPLATE, "");
    if remainder.contains("{{") || remainder.contains("}}") {
        return false;
    }
    let remainder = remainder.trim();
    if remainder.is_empty() {
        return true;
    }
    is_dns1123_label(remainder)
}

fn normalize_services(input: &[Service]) -> Vec<Service> {
    input
        .iter()
        .map(|s| {
            let mut s = s.clone();
            if s.scheme.is_empty() {
                s.scheme = "http".to_string();
            }
            s
        })
        .collect()
}

fn service_ports(services: &[Service]) -> Vec<i64> {
    services
        .iter()
        .filter(|s| s.port > 0)
        .map(|s| s.port)
        .collect()
}

fn normalize_list(input: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for v in input {
        let v = v.trim();
        if v.is_empty() || !seen.insert(v.to_string()) {
            continue;
        }
        out.push(v.to_string());
    }
    out
}

fn display_or(value: &str, fallback: &str) -> String {
    if value.trim().is_empty() {
        fallback.to_string()
    } else {
        value.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_app(root: &Path, folder: &str, manifest: &str, chart: &str) {
        let dir = root.join("apps").join(folder);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::File::create(dir.join(MANIFEST_FILE))
            .unwrap()
            .write_all(manifest.as_bytes())
            .unwrap();
        if !chart.is_empty() {
            std::fs::File::create(dir.join(CHART_FILE))
                .unwrap()
                .write_all(chart.as_bytes())
                .unwrap();
        }
    }

    fn ref_(name: &str, channel: &str, dir: &str, official: bool) -> SourceRef {
        SourceRef {
            name: name.into(),
            channel: channel.into(),
            dir: dir.into(),
            official,
            ..Default::default()
        }
    }

    #[test]
    fn loads_a_simple_app() {
        let dir = tempfile::tempdir().unwrap();
        write_app(
            dir.path(),
            "nginx",
            "name: nginx\ndisplayName: Nginx\ndescription: web\nservices:\n  - name: \"{{ .Release.Name }}\"\n    port: 80\n",
            "apiVersion: v2\nname: nginx\nversion: 1.2.3\n",
        );
        let c = Catalog::load(&[ref_(
            "official",
            "Prod",
            &dir.path().display().to_string(),
            true,
        )]);
        let app = c.get("nginx").unwrap();
        assert_eq!(app.display_name, "Nginx");
        assert_eq!(app.version, "1.2.3", "Chart.yaml version wins");
        assert_eq!(app.ports, vec![80]);
        assert_eq!(app.services[0].scheme, "http");
    }

    #[test]
    fn manifest_capabilities_are_exposed() {
        let dir = tempfile::tempdir().unwrap();
        write_app(dir.path(), "app", "name: app\ncapabilities: [env]\n", "");
        let c = Catalog::load(&[ref_(
            "official",
            "Prod",
            &dir.path().display().to_string(),
            true,
        )]);
        assert_eq!(c.get("app").unwrap().capabilities, vec!["env"]);
    }

    #[test]
    fn exposure_defaults_to_internet_on_and_can_opt_out() {
        let dir = tempfile::tempdir().unwrap();
        write_app(dir.path(), "on", "name: on\n", "");
        write_app(
            dir.path(),
            "off",
            "name: off\nexposure:\n  internet: false\n",
            "",
        );
        let c = Catalog::load(&[ref_(
            "official",
            "Prod",
            &dir.path().display().to_string(),
            true,
        )]);
        assert!(c.get("on").unwrap().exposure.internet);
        assert!(!c.get("off").unwrap().exposure.internet);
    }

    #[test]
    fn chart_icon_is_exposed_for_the_card() {
        let dir = tempfile::tempdir().unwrap();
        write_app(
            dir.path(),
            "nginx",
            "name: nginx\nicon: \"NG\"\n",
            "apiVersion: v2\nname: nginx\nversion: 1.2.3\nicon: https://example.test/nginx.png\n",
        );
        let c = Catalog::load(&[ref_(
            "official",
            "Prod",
            &dir.path().display().to_string(),
            true,
        )]);
        let app = c.get("nginx").unwrap();
        assert_eq!(
            app.icon, "NG",
            "the manifest text icon is kept as a fallback"
        );
        assert_eq!(app.icon_url, "https://example.test/nginx.png");
        assert_eq!(c.list()[0].icon_url, "https://example.test/nginx.png");
    }

    #[test]
    fn user_source_overrides_official() {
        let official = tempfile::tempdir().unwrap();
        let user = tempfile::tempdir().unwrap();
        write_app(official.path(), "app", "name: app\nversion: 1.0.0\n", "");
        write_app(user.path(), "app", "name: app\nversion: 9.9.9\n", "");
        let c = Catalog::load(&[
            ref_(
                "official",
                "Prod",
                &official.path().display().to_string(),
                true,
            ),
            ref_("mine", "Prod", &user.path().display().to_string(), false),
        ]);
        assert_eq!(c.get("app").unwrap().version, "9.9.9");
        assert_eq!(c.get("app").unwrap().source, "mine");
    }

    #[test]
    fn manifest_name_must_match_folder() {
        let dir = tempfile::tempdir().unwrap();
        write_app(dir.path(), "nginx", "name: other\nversion: 1.0.0\n", "");
        let c = Catalog::load(&[ref_(
            "official",
            "Prod",
            &dir.path().display().to_string(),
            true,
        )]);
        assert!(!c.has("nginx"));
    }

    #[test]
    fn channels_are_collected_for_the_winning_source() {
        let dir = tempfile::tempdir().unwrap();
        write_app(dir.path(), "app", "name: app\nversion: 1.0.0\n", "");
        let c = Catalog::load(&[
            ref_("official", "Prod", &dir.path().display().to_string(), true),
            ref_(
                "official",
                "Develop",
                &dir.path().display().to_string(),
                true,
            ),
        ]);
        let app = c.get("app").unwrap();
        assert_eq!(app.channels, vec!["Develop", "Prod"]);
        assert_eq!(app.channel, "Prod", "Prod wins");
    }

    #[test]
    fn an_app_is_pinned_to_its_exact_source_and_channel() {
        let official = tempfile::tempdir().unwrap();
        let user = tempfile::tempdir().unwrap();
        write_app(official.path(), "app", "name: app\nversion: 1.0.0\n", "");
        write_app(user.path(), "app", "name: app\nversion: 9.9.9\n", "");
        let c = Catalog::load(&[
            ref_(
                "official",
                "Prod",
                &official.path().display().to_string(),
                true,
            ),
            ref_("mine", "Prod", &user.path().display().to_string(), false),
        ]);
        // The winner is still the user source for new installs.
        assert_eq!(c.get("app").unwrap().source, "mine");
        // An installed app keeps resolving from the source it confirmed.
        let pinned = c.get_pinned("app", "official", "Prod").unwrap();
        assert_eq!(pinned.source, "official");
        assert_eq!(pinned.version, "1.0.0");
        assert!(c.get_pinned("app", "official", "Develop").is_err());
        assert_eq!(
            c.get_from_source("app", "mine", "").unwrap().version,
            "9.9.9"
        );
    }

    #[test]
    fn an_explicit_channel_is_not_swapped_for_prod() {
        let prod = tempfile::tempdir().unwrap();
        let dev = tempfile::tempdir().unwrap();
        write_app(prod.path(), "app", "name: app\nversion: 1.0.0\n", "");
        write_app(dev.path(), "app", "name: app\nversion: 2.0.0-rc.1\n", "");
        let c = Catalog::load(&[
            ref_("mine", "Prod", &prod.path().display().to_string(), false),
            ref_("mine", "Develop", &dev.path().display().to_string(), false),
        ]);
        assert_eq!(
            c.get_pinned("app", "mine", "Develop").unwrap().version,
            "2.0.0-rc.1"
        );
        assert_eq!(
            c.get_pinned("app", "mine", "Prod").unwrap().version,
            "1.0.0"
        );
    }

    #[test]
    fn service_name_template_validation() {
        assert!(valid_service_name_template("{{ .Release.Name }}"));
        assert!(valid_service_name_template("my-app"));
        assert!(!valid_service_name_template("my-{{ .Release.Name }}"));
        assert!(!valid_service_name_template("{{ .Values.foo }}"));
        assert!(!valid_service_name_template(""));
        assert!(!valid_service_name_template("Bad Name"));
    }

    #[test]
    fn loaded_schemas_are_whitelisted_at_every_object_level() {
        let dir = tempfile::tempdir().unwrap();
        write_app(
            dir.path(),
            "app",
            "name: app\nschema:\n  type: object\n  properties:\n    smtp:\n      type: object\n      properties:\n        host: { type: string }\n    port: { type: integer }\n",
            "",
        );
        let c = Catalog::load(&[ref_(
            "official",
            "Prod",
            &dir.path().display().to_string(),
            true,
        )]);
        let schema = c.get("app").unwrap().schema;
        assert_eq!(schema["additionalProperties"], serde_json::json!(false));
        assert_eq!(
            schema["properties"]["smtp"]["additionalProperties"],
            serde_json::json!(false),
            "nested property objects are whitelisted too"
        );
        assert!(schema["properties"]["port"]
            .get("additionalProperties")
            .is_none());
    }

    #[test]
    fn a_map_typed_additional_properties_schema_is_preserved() {
        let dir = tempfile::tempdir().unwrap();
        write_app(
            dir.path(),
            "app",
            "name: app\nschema:\n  type: object\n  properties:\n    labels:\n      type: object\n      additionalProperties: { type: string }\n  additionalProperties: { type: string }\n",
            "",
        );
        let c = Catalog::load(&[ref_(
            "official",
            "Prod",
            &dir.path().display().to_string(),
            true,
        )]);
        let schema = c.get("app").unwrap().schema;
        assert_eq!(
            schema["additionalProperties"],
            serde_json::json!({ "type": "string" }),
            "an explicit map schema is the per-key whitelist"
        );
        assert_eq!(
            schema["properties"]["labels"]["additionalProperties"],
            serde_json::json!({ "type": "string" }),
            "nested map schemas are preserved too"
        );
    }

    #[test]
    fn an_explicit_additional_properties_allow_is_overridden() {
        let dir = tempfile::tempdir().unwrap();
        write_app(
            dir.path(),
            "app",
            "name: app\nschema:\n  type: object\n  additionalProperties: true\n  properties:\n    port: { type: integer }\n",
            "",
        );
        let c = Catalog::load(&[ref_(
            "official",
            "Prod",
            &dir.path().display().to_string(),
            true,
        )]);
        assert_eq!(
            c.get("app").unwrap().schema["additionalProperties"],
            serde_json::json!(false)
        );
    }
}
