//! API-owned node settings (D1).
//!
//! Node configuration that must survive a web upgrade lives here instead of in
//! Helm values. The installer contract deliberately keeps rebuilding only the
//! eight keys in [`crate::upgrade::overrides::KEYS`]; everything else comes from
//! the new pack, so a toggle stored in Helm is reset by the next upgrade. This
//! store is the API-owned home for those toggles; the chart always renders the
//! capability and this file decides whether it is on.
//!
//! The document is versioned, written atomically (temp file + fsync + rename +
//! parent-directory fsync, via [`crate::chartsrepo::write_atomic`]) and
//! migrated on load. A future schema bump adds a migration arm rather than
//! guessing at the old shape. A corrupt or newer-than-supported document fails
//! closed: reads keep working, writes are refused so a bad file is never
//! silently overwritten.
//!
//! The first Buddy receive setting is seeded only when the file does not exist
//! yet, so a node that enabled receive through Helm keeps it after the upgrade.
//! A web upgrade seeds from the *current* release's `helm get values` before the
//! new pack's values are applied ([`seed_from_helm_if_missing`]); a fresh
//! install seeds from the chart-rendered `NASLOS_BUDDY_SEED_*` values. Once the
//! file exists the Helm values are ignored forever.
//!
//! The seed records the host mountpoint, not an inferred dataset name. The
//! startup reconciler resolves the dataset name from the agent's mountpoint
//! listing ([`dataset_for_mountpoint`]), so a dataset with a custom
//! `zfs set mountpoint` is not turned into a non-existent name.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// The only schema version this code writes.
///
/// v2 added the SMART self-test section (FR-DHK-07), v3 added the UPS NUT client
/// section (FR-UPS), v4 added the disaster-recovery config-backup section
/// (FR-CFG-08), v5 added first-run setup state (FR-EASY-01), v6 added the
/// NetBird remote-access section (FR-NB-01), v7 added the server display
/// name/timezone section (FR-EASY-11); v8 added the share-link section
/// (FR-LINK) and AI model-connection metadata (FR-RAG-02); v9 added per-dataset
/// indexing settings and cloud consent (FR-RAG-05/06); the sections are
/// defaulted, so an older document loads and is backed up before the rewrite.
/// A document with no setup record is seeded from whether a pool already
/// exists ([`SetupSettings::seeded`]).
///
/// Rollback: the v8 (N-1) build refuses a version newer than 8, so rolling back
/// after a v9 file has been written requires restoring the
/// `node-settings.json.pre-migrate-*` copy made on the v8→v9 rewrite (documented
/// in docs/search.md, docs/operations.md and docs/deployment.md).
pub const SCHEMA_VERSION: u32 = 9;

/// The default NetBird management server (NetBird Cloud, D7).
pub const DEFAULT_NETBIRD_MANAGEMENT_URL: &str = "https://api.netbird.io:443";

/// The fixed Secret the API writes UPS NUT credentials into. The Secret is the
/// only place a username or password is stored; node settings and the config
/// export only ever carry the boolean [`UpsSettings::credentials_set`].
pub const UPS_CREDENTIALS_SECRET: &str = "naslos-ups-credentials";

const DEFAULT_FILE: &str = "/var/lib/naslos/node-settings.json";
const DEFAULT_POOL_HOST_ROOT: &str = "/var/mnt";
const DEFAULT_MOUNT_ROOT: &str = "/pools";

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NodeSettings {
    /// `0` accepts a pre-versioned legacy document (migrated on load).
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub buddy: BuddySettings,
    /// Network NUT client settings (FR-UPS). Secrets are never here: the
    /// credentials live in the `naslos-ups-credentials` Secret.
    #[serde(default)]
    pub ups: UpsSettings,
    /// Scheduled SMART self-tests (FR-DHK-07), additive in schema v2.
    #[serde(default, rename = "smartSelfTests")]
    pub smart_selftests: SmartSelfTestSettings,
    /// Scheduled disaster-recovery config backups (FR-CFG-08), additive in v4.
    #[serde(default)]
    pub dr: DrSettings,
    /// First-run guided-setup state (FR-EASY-01), additive in v5. `None` marks
    /// a document with no setup record; `load` seeds and persists one. The
    /// `skip_serializing_if` keeps the upgrade seed (`seed_from_helm_if_missing`)
    /// writing a document with no setup record, so the new API seeds it from
    /// pool presence on its first start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup: Option<SetupSettings>,
    /// Basic server identity and display timezone (FR-EASY-11), additive in v7.
    /// The host clock and every schedule stay in UTC; this only names the node
    /// and tells the UI how to display times and seed new schedule defaults.
    #[serde(default)]
    pub server: ServerSettings,
    /// NetBird remote-access settings (FR-NB-01), additive in v6. The setup
    /// key is never stored here: it lives only in the `naslos-netbird-setup`
    /// Secret in the key-custody namespace.
    #[serde(default)]
    pub remote_access: RemoteAccessSettings,
    /// Share-link feature settings (FR-LINK), additive in schema v8. Disabled
    /// by default after an upgrade until an admin enables it.
    #[serde(default)]
    pub share_links: ShareLinksSettings,
    /// AI model-connection metadata (FR-RAG-02), additive in v8. API keys are
    /// never stored here: they live in Secrets in the key-custody namespace.
    #[serde(default)]
    pub ai: AiSettings,
}

/// Default maximum share-link lifetime in days (FR-LINK-03).
pub const DEFAULT_SHARE_MAX_EXPIRY_DAYS: u32 = 90;
/// Upper bound accepted for the admin-configurable maximum (10 years).
pub const MAX_SHARE_MAX_EXPIRY_DAYS: u32 = 3650;

/// API-owned share-link settings (FR-LINK). The listener is always rendered by
/// the chart; this section decides whether links are live and whether the
/// public `share.<domain>` reach is enabled. Both are off after an upgrade.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ShareLinksSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub public_reach: bool,
    #[serde(default = "default_share_max_expiry_days")]
    pub max_expiry_days: u32,
}

fn default_share_max_expiry_days() -> u32 {
    DEFAULT_SHARE_MAX_EXPIRY_DAYS
}

impl Default for ShareLinksSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            public_reach: false,
            max_expiry_days: DEFAULT_SHARE_MAX_EXPIRY_DAYS,
        }
    }
}

impl ShareLinksSettings {
    pub fn normalize(&self) -> Result<Self, String> {
        if self.max_expiry_days == 0 || self.max_expiry_days > MAX_SHARE_MAX_EXPIRY_DAYS {
            return Err(format!(
                "maxExpiryDays must be between 1 and {MAX_SHARE_MAX_EXPIRY_DAYS}"
            ));
        }
        if self.public_reach && !self.enabled {
            return Err("publicReach requires share links to be enabled".to_string());
        }
        Ok(Self {
            enabled: self.enabled,
            public_reach: self.public_reach,
            max_expiry_days: self.max_expiry_days,
        })
    }
}

/// The OpenAI-compatible provider presets (FR-RAG-01). Values are serialized
/// lowercase and are part of the API contract.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AiProvider {
    Openai,
    Mistral,
    Gemini,
    Openrouter,
    Ollama,
    #[default]
    Custom,
}

impl AiProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            AiProvider::Openai => "openai",
            AiProvider::Mistral => "mistral",
            AiProvider::Gemini => "gemini",
            AiProvider::Openrouter => "openrouter",
            AiProvider::Ollama => "ollama",
            AiProvider::Custom => "custom",
        }
    }
}

/// One saved model connection. Metadata only: `hasApiKey` is a server-owned
/// flag mirroring the presence of the connection's Secret (like
/// [`UpsSettings::credentials_set`]); the key itself never enters this file.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AiConnection {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub provider: AiProvider,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub embedding_model: String,
    #[serde(default)]
    pub embedding_dimension: Option<u32>,
    #[serde(default)]
    pub answer_model: String,
    #[serde(default)]
    pub private_network: bool,
    #[serde(default)]
    pub enabled: bool,
    /// Server-owned: whether the connection's key Secret exists. A save body
    /// cannot set it and an export never carries it.
    #[serde(default)]
    pub has_api_key: bool,
}

/// The OCR languages shipped in the extractor image (FR-RAG-11), with the
/// stable Tesseract language codes used on the command line.
pub const OCR_LANGUAGES: [(&str, &str); 9] = [
    ("eng", "English"),
    ("ukr", "Ukrainian"),
    ("fra", "French"),
    ("deu", "German"),
    ("spa", "Spanish"),
    ("ita", "Italian"),
    ("por", "Portuguese"),
    ("pol", "Polish"),
    ("nld", "Dutch"),
];
/// Default OCR language (FR-RAG-11).
pub const DEFAULT_OCR_LANGUAGE: &str = "eng";
/// Default per-dataset maximum file size for extraction (50 MiB).
pub const DEFAULT_INDEX_MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;
/// Smallest accepted maximum file size (1 KiB).
pub const MIN_INDEX_MAX_FILE_BYTES: u64 = 1024;
/// Largest accepted maximum file size (1 GiB).
pub const MAX_INDEX_MAX_FILE_BYTES: u64 = 1024 * 1024 * 1024;
pub const MAX_INDEX_EXCLUDED_FOLDERS: usize = 64;

fn default_ocr_languages() -> Vec<String> {
    vec![DEFAULT_OCR_LANGUAGE.to_string()]
}

fn default_index_max_file_bytes() -> u64 {
    DEFAULT_INDEX_MAX_FILE_BYTES
}

/// Recorded consent to send extracted text (embeddings or answers) from a
/// dataset to a cloud provider (FR-RAG-06). Local/private connections do not
/// require one. Changing to another provider requires a new consent.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CloudConsent {
    #[serde(default)]
    pub provider: AiProvider,
    #[serde(default)]
    pub connection_id: String,
    /// Dataset GUID (the settings key).
    #[serde(default)]
    pub dataset: String,
    /// Dataset name at the time consent was given, for display and audit.
    #[serde(default)]
    pub dataset_name: String,
    #[serde(default)]
    pub accepted_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Per-dataset indexing settings (FR-RAG-05/06), additive in schema v9.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DatasetIndexSettings {
    /// Dataset GUID (or dataset name when the assistant has no GUID).
    #[serde(default)]
    pub dataset: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub embedding_connection_id: String,
    /// Embedding model override; the API defaults it to the connection model.
    #[serde(default)]
    pub embedding_model: String,
    /// Optional answers connection (FR-RAG-05); empty means no answer model.
    #[serde(default)]
    pub answer_connection_id: String,
    #[serde(default)]
    pub answer_model: String,
    #[serde(default = "default_ocr_languages")]
    pub ocr_languages: Vec<String>,
    #[serde(default)]
    pub excluded_folders: Vec<String>,
    #[serde(default = "default_index_max_file_bytes")]
    pub max_file_bytes: u64,
    #[serde(default)]
    pub monthly_token_cap: Option<u64>,
    #[serde(default)]
    pub cloud_consent: Option<CloudConsent>,
    /// FR-RAG-06 consent for a cloud answer provider that differs from the
    /// embedding provider (or when embeddings stay local). Additive in v9.
    #[serde(default)]
    pub answer_cloud_consent: Option<CloudConsent>,
}

impl Default for DatasetIndexSettings {
    fn default() -> Self {
        Self {
            dataset: String::new(),
            enabled: false,
            embedding_connection_id: String::new(),
            embedding_model: String::new(),
            answer_connection_id: String::new(),
            answer_model: String::new(),
            ocr_languages: default_ocr_languages(),
            excluded_folders: Vec::new(),
            max_file_bytes: DEFAULT_INDEX_MAX_FILE_BYTES,
            monthly_token_cap: None,
            cloud_consent: None,
            answer_cloud_consent: None,
        }
    }
}

/// Normalize and validate one dataset's indexing settings. `label` is used in
/// error messages (the settings key is not echoed as a secret).
pub fn normalize_dataset_index_settings(
    mut settings: DatasetIndexSettings,
) -> Result<DatasetIndexSettings, String> {
    settings.dataset = settings.dataset.trim().to_string();
    if settings.dataset.is_empty() {
        return Err("dataset is required".to_string());
    }
    if settings.dataset.len() > 256 || settings.dataset.chars().any(char::is_control) {
        return Err("dataset must be at most 256 characters without control characters".into());
    }
    for (label, value) in [
        (
            "embeddingConnectionId",
            &mut settings.embedding_connection_id,
        ),
        ("embeddingModel", &mut settings.embedding_model),
        ("answerConnectionId", &mut settings.answer_connection_id),
        ("answerModel", &mut settings.answer_model),
    ] {
        *value = value.trim().to_string();
        if value.len() > 200 || value.chars().any(char::is_control) {
            return Err(format!(
                "{label} must be at most 200 characters without control characters"
            ));
        }
    }
    let mut languages: Vec<String> = settings
        .ocr_languages
        .iter()
        .map(|language| language.trim().to_ascii_lowercase())
        .filter(|language| !language.is_empty())
        .collect();
    if languages.is_empty() {
        languages.push(DEFAULT_OCR_LANGUAGE.to_string());
    }
    for language in &languages {
        if !OCR_LANGUAGES.iter().any(|(code, _)| code == language) {
            return Err(format!(
                "unsupported OCR language {language:?}; choose from {}",
                OCR_LANGUAGES
                    .iter()
                    .map(|(code, _)| *code)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    languages.sort();
    languages.dedup();
    settings.ocr_languages = languages;

    let mut excluded: Vec<String> = Vec::new();
    for raw in &settings.excluded_folders {
        let cleaned = raw.trim().trim_matches('/').replace('\\', "/");
        if cleaned.is_empty() {
            continue;
        }
        if cleaned.len() > 512
            || cleaned.contains('\0')
            || cleaned.chars().any(|c| c == '\n' || c == '\r')
            || cleaned.split('/').any(|part| {
                part.is_empty()
                    || part == "."
                    || part == ".."
                    || part == ".zfs"
                    || part == ".naslos"
            })
        {
            return Err(format!(
                "excluded folder {raw:?} must be a relative folder inside the dataset (no .., .zfs or .naslos)"
            ));
        }
        excluded.push(cleaned);
    }
    excluded.sort();
    excluded.dedup();
    if excluded.len() > MAX_INDEX_EXCLUDED_FOLDERS {
        return Err(format!(
            "at most {MAX_INDEX_EXCLUDED_FOLDERS} excluded folders are allowed"
        ));
    }
    settings.excluded_folders = excluded;

    if settings.max_file_bytes < MIN_INDEX_MAX_FILE_BYTES
        || settings.max_file_bytes > MAX_INDEX_MAX_FILE_BYTES
    {
        return Err(format!(
            "maxFileBytes must be between {MIN_INDEX_MAX_FILE_BYTES} and {MAX_INDEX_MAX_FILE_BYTES}"
        ));
    }
    if let Some(cap) = settings.monthly_token_cap {
        if cap == 0 {
            return Err("monthlyTokenCap must be positive when set".to_string());
        }
    }
    for consent in [
        settings.cloud_consent.as_mut(),
        settings.answer_cloud_consent.as_mut(),
    ]
    .into_iter()
    .flatten()
    {
        consent.dataset = settings.dataset.clone();
        consent.dataset_name = consent.dataset_name.trim().to_string();
        consent.connection_id = consent.connection_id.trim().to_string();
        if consent.dataset_name.len() > 256 || consent.dataset_name.chars().any(char::is_control) {
            return Err("cloud consent dataset name is invalid".to_string());
        }
    }
    Ok(settings)
}

/// The `ai` section of node settings (FR-RAG-02/05), additive in schema v8/v9.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AiSettings {
    #[serde(default)]
    pub connections: Vec<AiConnection>,
    /// Per-dataset indexing settings (FR-RAG-05/06), v9.
    #[serde(default)]
    pub datasets: Vec<DatasetIndexSettings>,
}

impl AiSettings {
    pub fn dataset(&self, key: &str) -> Option<&DatasetIndexSettings> {
        self.datasets.iter().find(|entry| entry.dataset == key)
    }

    /// Insert or replace one dataset's settings (normalized), preserving order.
    pub fn upsert_dataset(&mut self, mut settings: DatasetIndexSettings) -> Result<(), String> {
        settings = normalize_dataset_index_settings(settings)?;
        if let Some(existing) = self
            .datasets
            .iter_mut()
            .find(|entry| entry.dataset == settings.dataset)
        {
            *existing = settings;
        } else {
            self.datasets.push(settings);
        }
        Ok(())
    }

    pub fn remove_dataset(&mut self, key: &str) -> bool {
        let before = self.datasets.len();
        self.datasets.retain(|entry| entry.dataset != key);
        before != self.datasets.len()
    }
}

/// The secret-free AI projection included in the config export. Keys and the
/// server-owned `hasApiKey` flag are omitted; an import does not apply this
/// section (it is API-owned via `/api/ai/connections`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExportAi {
    pub connections: Vec<ExportAiConnection>,
    /// Per-dataset indexing settings (FR-RAG-05/06). API-owned like the
    /// connections; an import accepts the shape but does not apply it.
    #[serde(default)]
    pub datasets: Vec<DatasetIndexSettings>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExportAiConnection {
    pub id: String,
    pub name: String,
    pub provider: AiProvider,
    pub base_url: String,
    pub embedding_model: String,
    pub embedding_dimension: Option<u32>,
    pub answer_model: String,
    pub private_network: bool,
    pub enabled: bool,
}

/// The longest accepted server display name (Unicode scalar values).
pub const MAX_SERVER_DISPLAY_NAME: usize = 64;
/// The longest accepted IANA timezone identifier.
pub const MAX_TIMEZONE_LEN: usize = 64;

/// Basic server identity and display timezone (FR-EASY-11).
///
/// Both fields are display/declaration settings only: Talos stays on UTC and
/// schedules are still stored and evaluated in UTC. An empty timezone means
/// the default (UTC).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ServerSettings {
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub timezone: String,
}

impl ServerSettings {
    /// Trim and validate. The timezone must look like an IANA identifier
    /// (`UTC`, `Europe/Berlin`, `Etc/GMT+2`, ...); the shape is validated
    /// without adding a timezone database dependency.
    pub fn normalize(&self) -> Result<Self, String> {
        let display_name = self.display_name.trim().to_string();
        if display_name.chars().count() > MAX_SERVER_DISPLAY_NAME {
            return Err(format!(
                "displayName must be at most {MAX_SERVER_DISPLAY_NAME} characters"
            ));
        }
        if display_name.chars().any(char::is_control) {
            return Err("displayName must not contain control characters".to_string());
        }
        let timezone = self.timezone.trim().to_string();
        if !timezone.is_empty() {
            if timezone.len() > MAX_TIMEZONE_LEN {
                return Err(format!(
                    "timezone must be at most {MAX_TIMEZONE_LEN} characters"
                ));
            }
            if !is_valid_timezone(&timezone) {
                return Err(
                    "timezone must be an IANA name such as Europe/Berlin or UTC".to_string()
                );
            }
        }
        Ok(Self {
            display_name,
            timezone,
        })
    }
}

fn is_valid_timezone(value: &str) -> bool {
    let mut segments = 0usize;
    for part in value.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return false;
        }
        if !part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '+')
        {
            return false;
        }
        if segments == 0 && (part.starts_with('+') || part.starts_with('-')) {
            return false;
        }
        segments += 1;
    }
    segments > 0
}

/// API-owned NetBird remote-access settings (FR-NB-01, D1, D7). The setup key
/// is deliberately absent; it is stored only in a Secret and never returned.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RemoteAccessSettings {
    #[serde(default = "default_management_url")]
    pub management_url: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub last_apply: Option<chrono::DateTime<chrono::Utc>>,
}

fn default_management_url() -> String {
    DEFAULT_NETBIRD_MANAGEMENT_URL.to_string()
}

impl Default for RemoteAccessSettings {
    fn default() -> Self {
        Self {
            management_url: default_management_url(),
            enabled: false,
            last_apply: None,
        }
    }
}

/// The interface mode chosen for the guided (Easy) or full (Advanced) UI.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum InterfaceMode {
    /// Guided navigation: Home, Folders, Apps, Remote access, Backup, Users,
    /// Settings.
    #[default]
    Easy,
    /// The complete grouped sidebar.
    Advanced,
}

impl InterfaceMode {
    pub fn as_str(self) -> &'static str {
        match self {
            InterfaceMode::Easy => "easy",
            InterfaceMode::Advanced => "advanced",
        }
    }
}

/// The stored state of one guided-setup step. An absent key means the step
/// has not been visited.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum StepStatus {
    Done,
    Skipped,
}

/// First-run setup state (FR-EASY-01).
///
/// The wizard steps themselves are E3; this section records whether setup is
/// complete (and when), each step's `done`/`skipped` state, and the node's
/// default interface mode for users who have not picked a personal preference.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SetupSettings {
    #[serde(default)]
    pub completed: bool,
    /// Serialized as `null` when unset so the API/export shape is stable
    /// (`completed`, `completedAt`, `steps`, `defaultMode`).
    #[serde(default)]
    pub completed_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default)]
    pub steps: BTreeMap<String, StepStatus>,
    #[serde(default = "default_interface_mode")]
    pub default_mode: InterfaceMode,
}

fn default_interface_mode() -> InterfaceMode {
    InterfaceMode::Easy
}

impl Default for SetupSettings {
    fn default() -> Self {
        Self {
            completed: false,
            completed_at: None,
            steps: BTreeMap::new(),
            default_mode: InterfaceMode::Easy,
        }
    }
}

impl SetupSettings {
    /// The fail-safe state shown while the migration seed is pending (or a
    /// document has no usable setup record): treat the node as already set up
    /// in Advanced so an existing node never sees the wizard. `completedAt`
    /// stays null because nothing actually completed.
    pub fn fail_safe() -> Self {
        Self {
            completed: true,
            completed_at: None,
            steps: BTreeMap::new(),
            default_mode: InterfaceMode::Advanced,
        }
    }

    /// The migration seed: an existing pool means this is an upgraded node, so
    /// the wizard is skipped and the full interface is the default; a fresh
    /// node starts incomplete with Easy mode.
    pub fn seeded(existing_pool: bool, now: chrono::DateTime<chrono::Utc>) -> Self {
        if existing_pool {
            Self {
                completed: true,
                completed_at: Some(now),
                steps: BTreeMap::new(),
                default_mode: InterfaceMode::Advanced,
            }
        } else {
            Self::default()
        }
    }
}

/// Scheduled SMART self-test settings (schema v2).
///
/// `short` runs weekly and `long` monthly by default, both editable from the
/// UI. `run_at` is the UTC `HH:MM` both cadences anchor to (a short test does
/// not start while a long one is due today). `skip_standby` leaves a parked
/// disk asleep rather than spinning it up for a test.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SmartSelfTestSettings {
    /// Master switch for the scheduler. Run-test-now is independent of it.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Weekly short-test day and time (`Mon 02:00`, UTC).
    #[serde(default = "default_short_run_at")]
    pub short_run_at: String,
    /// Monthly long-test day-of-month and time (`1 03:00`, UTC).
    #[serde(default = "default_long_run_at")]
    pub long_run_at: String,
    /// Skip a disk that is in standby instead of waking it (FR-DHK-07).
    #[serde(default = "default_true")]
    pub skip_standby: bool,
    /// Do not start a self-test while any pool runs a scrub or resilver.
    #[serde(default = "default_true")]
    pub skip_during_scrub: bool,
}

fn default_true() -> bool {
    true
}

fn default_short_run_at() -> String {
    "Sun 02:00".to_string()
}

fn default_long_run_at() -> String {
    "1 03:00".to_string()
}

impl Default for SmartSelfTestSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            short_run_at: default_short_run_at(),
            long_run_at: default_long_run_at(),
            skip_standby: true,
            skip_during_scrub: true,
        }
    }
}

impl SmartSelfTestSettings {
    /// Normalize and validate a save. The `runAt` values must parse; a bad
    /// value is refused rather than silently replaced.
    pub fn normalize(&self) -> Result<Self, String> {
        let mut next = self.clone();
        next.short_run_at = next
            .short_run_at
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        next.long_run_at = next
            .long_run_at
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        crate::smart_selftest_schedule::parse_weekly(&next.short_run_at)?;
        crate::smart_selftest_schedule::parse_monthly(&next.long_run_at)?;
        Ok(next)
    }
}

/// The fixed logical backup source name for a scheduled config export. It is a
/// separate Buddy/cloud source so the small config document never mixes with a
/// dataset's ZFS stream and retention is independent.
pub const DR_SOURCE: &str = "naslos-dr-config";

fn default_dr_keep() -> usize {
    7
}

fn default_dr_run_at() -> String {
    "03:30".to_string()
}

/// Scheduled disaster-recovery config backups.
///
/// The schedule and its targets are declarative and survive a web upgrade. The
/// `last*` fields are run state and are **not** part of the config export
/// projection ([`ExportDr`]); the checklist "acknowledged" map is per-item UI
/// state persisted here so it survives a browser reset.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DrSettings {
    #[serde(default)]
    pub enabled: bool,
    /// Cloud destination ids (`/api/cloud/destinations`).
    #[serde(default)]
    pub cloud_destinations: Vec<String>,
    /// Buddy receiver base URLs.
    #[serde(default)]
    pub buddy_receivers: Vec<String>,
    #[serde(default)]
    pub cadence: crate::schedule::Cadence,
    #[serde(default = "default_dr_run_at")]
    pub run_at: String,
    /// How many copies to retain per target (whole lineages/chains).
    #[serde(default = "default_dr_keep")]
    pub keep: usize,
    /// Escrow checklist acknowledgements: item id → RFC 3339 timestamp.
    #[serde(default)]
    pub acknowledged: BTreeMap<String, String>,
    #[serde(default, rename = "lastRun", skip_serializing_if = "Option::is_none")]
    pub last_run: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(
        default,
        rename = "lastResult",
        skip_serializing_if = "String::is_empty"
    )]
    pub last_result: String,
    #[serde(
        default,
        rename = "lastError",
        skip_serializing_if = "String::is_empty"
    )]
    pub last_error: String,
    /// Per-target outcome of the last run (`ok` or `failed`).
    #[serde(
        default,
        rename = "lastTargets",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub last_targets: BTreeMap<String, String>,
    /// Whether the last run was user-triggered ("Back up now"). A manual run is
    /// audited as manual and excluded from the scheduled-failure hysteresis.
    #[serde(default, rename = "lastManual")]
    pub last_manual: bool,
    #[serde(default, rename = "nextRun", skip_serializing_if = "Option::is_none")]
    pub next_run: Option<chrono::DateTime<chrono::Utc>>,
}

impl Default for DrSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            cloud_destinations: Vec::new(),
            buddy_receivers: Vec::new(),
            cadence: crate::schedule::Cadence::Daily,
            run_at: default_dr_run_at(),
            keep: default_dr_keep(),
            acknowledged: BTreeMap::new(),
            last_run: None,
            last_result: String::new(),
            last_error: String::new(),
            last_targets: BTreeMap::new(),
            last_manual: false,
            next_run: None,
        }
    }
}

impl DrSettings {
    /// The canonical target list: trimmed, de-duplicated and sorted, so a
    /// reordered save is a no-op and retention keys are stable.
    pub fn targets(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .cloud_destinations
            .iter()
            .map(|id| format!("cloud:{}", id.trim()))
            .chain(
                self.buddy_receivers
                    .iter()
                    .map(|url| format!("buddy:{}", url.trim())),
            )
            .filter(|target| !target.ends_with(':'))
            .collect();
        out.sort();
        out.dedup();
        out
    }

    pub fn is_empty_targets(&self) -> bool {
        self.cloud_destinations.iter().all(|v| v.trim().is_empty())
            && self.buddy_receivers.iter().all(|v| v.trim().is_empty())
    }
}

/// Buddy Backup receive-side settings.
///
/// `receiveDataset` is the declarative value the operator picks. The two paths
/// are server-resolved, not user input: `receiveHostPath` is the dataset's
/// mountpoint as reported by the agent, and `receivePath` is the same mount
/// mapped into the API container through the fixed pools mount. Storing both
/// lets the startup reconciler revalidate the same dataset without the UI, but
/// the live receiver is only published after that validation.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BuddySettings {
    #[serde(default)]
    pub receive_enabled: bool,
    #[serde(default)]
    pub receive_dataset: String,
    #[serde(default)]
    pub receive_host_path: String,
    #[serde(default)]
    pub receive_path: String,
}

/// Which condition ends the shutdown-policy window (FR-UPS-03). One of the two
/// is active at a time: a battery-percent floor, or a wall-clock limit on how
/// long the node may run on battery.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ShutdownTrigger {
    /// Shut down when `batteryPercent` drops to the configured floor.
    #[default]
    BatteryPercent,
    /// Shut down after `onBatterySeconds` of continuous on-battery time.
    SecondsOnBattery,
}

/// Network NUT client settings (D2: a network client only; no USB and no new
/// privileged pod). The API polls the NUT server over TCP 3493 and triggers the
/// shutdown sequence itself.
///
/// Credentials never live in this document: the username and password are
/// written to the [`UPS_CREDENTIALS_SECRET`] Kubernetes Secret, and the JSON
/// carries only whether they are set. The config export is secret-free for the
/// same reason (FR-CFG-07).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UpsSettings {
    #[serde(default)]
    pub enabled: bool,
    /// The NUT server host or IP. Empty disables the poll even when `enabled`.
    #[serde(default)]
    pub host: String,
    /// The NUT server's TCP port (`upsd` default 3493).
    #[serde(default = "default_ups_port")]
    pub port: u16,
    /// The UPS name as `upsd` reports it (`LIST UPS`).
    #[serde(default)]
    pub ups_name: String,
    /// Whether the `naslos-ups-credentials` Secret has a username/password.
    /// Server-owned: a PUT cannot set it, only the credential write can.
    #[serde(default)]
    pub credentials_set: bool,
    #[serde(default)]
    pub shutdown_trigger: ShutdownTrigger,
    /// The battery percentage floor for `BatteryPercent` (1..=99).
    #[serde(default = "default_battery_percent")]
    pub battery_percent: u8,
    /// Continuously-on-battery seconds for `SecondsOnBattery` (>= 30).
    #[serde(default = "default_on_battery_seconds")]
    pub on_battery_seconds: u64,
    /// How long the graceful VM stop may take before it escalates to a forced
    /// stop (30..=1800). The sequence is the FR-UPS-04 state machine.
    #[serde(default = "default_vm_timeout")]
    pub graceful_vm_timeout_seconds: u64,
}

fn default_ups_port() -> u16 {
    3493
}
fn default_battery_percent() -> u8 {
    20
}
fn default_on_battery_seconds() -> u64 {
    300
}
fn default_vm_timeout() -> u64 {
    120
}

impl Default for UpsSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            host: String::new(),
            port: default_ups_port(),
            ups_name: String::new(),
            credentials_set: false,
            shutdown_trigger: ShutdownTrigger::BatteryPercent,
            battery_percent: default_battery_percent(),
            on_battery_seconds: default_on_battery_seconds(),
            graceful_vm_timeout_seconds: default_vm_timeout(),
        }
    }
}

/// A UPS setting was rejected. Typed so route handlers map it to `400` without
/// string matching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpsValidationError(pub String);

impl std::fmt::Display for UpsValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UpsValidationError {}

impl UpsSettings {
    /// Trim and validate a declarative UPS setting. Credentials are not part of
    /// this document, so this only checks the poll target and the policy
    /// bounds.
    pub fn normalize(&mut self) -> Result<(), UpsValidationError> {
        self.host = self.host.trim().to_string();
        self.ups_name = self.ups_name.trim().to_string();
        if self.port == 0 {
            self.port = default_ups_port();
        }
        if self.enabled || !self.host.is_empty() || !self.ups_name.is_empty() {
            if !self.host.is_empty() && self.host.contains(char::is_whitespace) {
                return Err(UpsValidationError(
                    "the UPS host must not contain whitespace".to_string(),
                ));
            }
            if self.host.contains(['\n', '\r']) {
                return Err(UpsValidationError(
                    "the UPS host must not contain a line break".to_string(),
                ));
            }
        }
        if self.enabled {
            if self.host.is_empty() {
                return Err(UpsValidationError(
                    "a UPS host is required when the UPS client is enabled".to_string(),
                ));
            }
            if self.ups_name.is_empty() {
                return Err(UpsValidationError(
                    "a UPS name is required when the UPS client is enabled".to_string(),
                ));
            }
            if self.ups_name.contains(char::is_whitespace) {
                return Err(UpsValidationError(
                    "the UPS name must not contain whitespace".to_string(),
                ));
            }
        }
        if self.battery_percent == 0 || self.battery_percent >= 100 {
            return Err(UpsValidationError(
                "batteryPercent must be between 1 and 99".to_string(),
            ));
        }
        // A too-short on-battery window would shut the node down on a blip.
        if self.on_battery_seconds < 30 {
            return Err(UpsValidationError(
                "onBatterySeconds must be at least 30".to_string(),
            ));
        }
        if !(30..=1800).contains(&self.graceful_vm_timeout_seconds) {
            return Err(UpsValidationError(
                "gracefulVmTimeoutSeconds must be between 30 and 1800".to_string(),
            ));
        }
        Ok(())
    }

    /// Whether the poll loop can run: enabled and a target configured.
    pub fn poll_ready(&self) -> bool {
        self.enabled && !self.host.is_empty() && !self.ups_name.is_empty()
    }
}

/// The secret-free UPS projection included in the config export (FR-CFG-07).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExportUps {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    pub ups_name: String,
    pub shutdown_trigger: ShutdownTrigger,
    pub battery_percent: u8,
    pub on_battery_seconds: u64,
    pub graceful_vm_timeout_seconds: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Export {
    pub buddy: ExportBuddy,
    pub ups: ExportUps,
    #[serde(default, rename = "smartSelfTests")]
    pub smart_selftests: ExportSmartSelfTests,
    pub dr: ExportDr,
    /// First-run setup state, including the per-step done/skipped map
    /// (FR-EASY-01). It carries no secrets.
    pub setup: SetupSettings,
    /// Server display name and timezone (FR-EASY-11). No secrets.
    pub server: ServerSettings,
    /// AI model-connection metadata (FR-RAG-02). No keys or key presence flags.
    #[serde(default)]
    pub ai: ExportAi,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExportBuddy {
    pub receive_enabled: bool,
    pub receive_dataset: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExportSmartSelfTests {
    pub enabled: bool,
    pub short_run_at: String,
    pub long_run_at: String,
    pub skip_standby: bool,
    pub skip_during_scrub: bool,
}

/// The declarative DR schedule and targets. Runtime status and the escrow
/// acknowledgement map are deliberately omitted: they are not configuration a
/// fresh node should inherit, and the acknowledgement is browser-owner state.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExportDr {
    pub enabled: bool,
    pub cadence: crate::schedule::Cadence,
    pub run_at: String,
    pub keep: usize,
    pub cloud_destinations: Vec<String>,
    pub buddy_receivers: Vec<String>,
}

impl NodeSettings {
    /// The setup section. An absent record (a migration seed waiting for the
    /// agent's pool listing) reads fail-safe: completed in Advanced, so no
    /// existing node is ever sent to the wizard and no unreachable agent can
    /// persist `completed=false`.
    pub fn setup_state(&self) -> SetupSettings {
        self.setup.clone().unwrap_or_else(SetupSettings::fail_safe)
    }

    pub fn export(&self) -> Export {
        Export {
            buddy: ExportBuddy {
                receive_enabled: self.buddy.receive_enabled,
                receive_dataset: self.buddy.receive_dataset.clone(),
            },
            ups: ExportUps {
                enabled: self.ups.enabled,
                host: self.ups.host.clone(),
                port: self.ups.port,
                ups_name: self.ups.ups_name.clone(),
                shutdown_trigger: self.ups.shutdown_trigger,
                battery_percent: self.ups.battery_percent,
                on_battery_seconds: self.ups.on_battery_seconds,
                graceful_vm_timeout_seconds: self.ups.graceful_vm_timeout_seconds,
            },
            smart_selftests: ExportSmartSelfTests {
                enabled: self.smart_selftests.enabled,
                short_run_at: self.smart_selftests.short_run_at.clone(),
                long_run_at: self.smart_selftests.long_run_at.clone(),
                skip_standby: self.smart_selftests.skip_standby,
                skip_during_scrub: self.smart_selftests.skip_during_scrub,
            },
            dr: ExportDr {
                enabled: self.dr.enabled,
                cadence: self.dr.cadence,
                run_at: self.dr.run_at.clone(),
                keep: self.dr.keep,
                cloud_destinations: self.dr.cloud_destinations.clone(),
                buddy_receivers: self.dr.buddy_receivers.clone(),
            },
            setup: self.setup_state(),
            server: self.server.clone(),
            ai: ExportAi {
                connections: self
                    .ai
                    .connections
                    .iter()
                    .map(|connection| ExportAiConnection {
                        id: connection.id.clone(),
                        name: connection.name.clone(),
                        provider: connection.provider,
                        base_url: connection.base_url.clone(),
                        embedding_model: connection.embedding_model.clone(),
                        embedding_dimension: connection.embedding_dimension,
                        answer_model: connection.answer_model.clone(),
                        private_network: connection.private_network,
                        enabled: connection.enabled,
                    })
                    .collect(),
                datasets: self.ai.datasets.clone(),
            },
        }
    }
}

/// The one-time migration seed the chart renders from the legacy Helm values.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Seed {
    pub enabled: bool,
    pub receive_host_path: String,
}

impl Seed {
    pub fn from_env() -> Self {
        Self {
            enabled: std::env::var("NASLOS_BUDDY_SEED_ENABLED")
                .map(|v| v == "true" || v == "1")
                .unwrap_or(false),
            receive_host_path: std::env::var("NASLOS_BUDDY_SEED_RECEIVE_HOST_PATH")
                .unwrap_or_default(),
        }
    }

    /// Build the initial document. The seed carries the legacy *mountpoint*, not
    /// a guessed dataset name: the startup reconciler resolves the name through
    /// the agent (`dataset_for_mountpoint`). A seed that points outside the
    /// fixed pool root is refused (receive disabled) rather than risking a
    /// write to an unrelated path.
    pub fn document(&self, host_root: &str, mount_root: &str) -> NodeSettings {
        let host_path = self.receive_host_path.trim().to_string();
        let mut buddy = BuddySettings {
            receive_enabled: self.enabled && !host_path.is_empty(),
            receive_host_path: host_path,
            ..Default::default()
        };
        if !buddy.receive_host_path.is_empty() {
            match map_rooted(&buddy.receive_host_path, host_root, mount_root) {
                Some(path) => buddy.receive_path = path,
                None => {
                    tracing::warn!(
                        "the seeded Buddy receive path {} is outside the pools root {}; Buddy receive is disabled until the dataset is chosen again",
                        buddy.receive_host_path,
                        host_root
                    );
                    buddy.receive_enabled = false;
                    buddy.receive_path.clear();
                }
            }
        }
        NodeSettings {
            version: SCHEMA_VERSION,
            buddy,
            ups: UpsSettings::default(),
            smart_selftests: SmartSelfTestSettings::default(),
            dr: DrSettings::default(),
            // Deliberately absent so the first load seeds it from pool
            // presence, including after a web upgrade seeded from Helm values.
            setup: None,
            server: ServerSettings::default(),
            remote_access: RemoteAccessSettings::default(),
            share_links: ShareLinksSettings::default(),
            ai: AiSettings::default(),
        }
    }
}

/// Persist the one-time seed from a web upgrade.
///
/// The web upgrader runs before the new release is installed, so it has the
/// *current* release's `helm get values` document. The new pack's
/// `values-installer.yaml` ships `buddy.enabled: false`, and the override
/// rebuild drops every `buddy.*` key, so seeding from the post-upgrade render
/// would silently lose a Helm-enabled receiver. This writes `node-settings.json`
/// only when it does not exist yet; after that the file is authoritative.
pub fn seed_from_helm_if_missing(path: &str, values: &serde_json::Value) -> Result<bool, String> {
    if path.is_empty() || Path::new(path).exists() {
        return Ok(false);
    }
    let buddy = values.get("buddy");
    let enabled = buddy
        .and_then(|value| value.get("enabled"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let receive_host_path = buddy
        .and_then(|value| value.get("receiveHostPath"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    let host_root = buddy
        .and_then(|value| value.get("poolsHostPath"))
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(DEFAULT_POOL_HOST_ROOT);
    let mount_root = buddy
        .and_then(|value| value.get("poolsMountPath"))
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(DEFAULT_MOUNT_ROOT);
    let document = Seed {
        enabled,
        receive_host_path,
    }
    .document(
        host_root.trim_end_matches('/'),
        mount_root.trim_end_matches('/'),
    );
    let mut bytes =
        serde_json::to_vec_pretty(&document).map_err(|e| format!("encoding node settings: {e}"))?;
    bytes.push(b'\n');
    crate::chartsrepo::write_atomic(path, &bytes, 0o600, 0o750)?;
    tracing::info!("seeded node settings at {path} from the current release's Buddy values");
    Ok(true)
}

/// Resolve the ZFS dataset name whose host mountpoint is `mountpoint`.
///
/// The seed and a hand-written document can only carry a mountpoint; the agent
/// is the source of truth for the name. A dataset with a custom
/// `zfs set mountpoint` therefore still resolves correctly.
pub fn dataset_for_mountpoint(
    datasets: &[crate::agent::Dataset],
    mountpoint: &str,
) -> Option<String> {
    let target = mountpoint.trim_end_matches('/');
    if target.is_empty() {
        return None;
    }
    datasets
        .iter()
        .find(|dataset| {
            !dataset.name.is_empty() && dataset.mountpoint.trim_end_matches('/') == target
        })
        .map(|dataset| dataset.name.clone())
}

/// A settings store backed by one versioned JSON file. An empty path is an
/// in-memory store for tests and for installs without a state volume.
pub struct Store {
    path: String,
    host_root: String,
    mount_root: String,
    inner: Mutex<NodeSettings>,
    /// Incremented on every successful Buddy write. The startup reconciler
    /// compares it so a retry cannot re-apply a snapshot an admin has replaced
    /// (or re-enable receive after a disable).
    generation: AtomicU64,
    /// UPS-section writes only. Kept apart from `generation` (Buddy's CAS
    /// token) so an unrelated save cannot invalidate a Buddy writer.
    ups_generation: AtomicU64,
    loaded: AtomicBool,
    load_error: Mutex<Option<String>>,
    #[cfg(test)]
    fail_writes: AtomicBool,
}

/// Why [`Store::update_buddy_if`] refused a write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateError {
    /// The caller's snapshot is older than the current settings.
    Stale,
    /// The store could not persist the new value.
    Failed(String),
}

impl std::fmt::Display for UpdateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UpdateError::Stale => write!(f, "node settings changed while the request was running"),
            UpdateError::Failed(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for UpdateError {}

impl Store {
    pub fn new(path: &str) -> Self {
        Self::with_roots(path, DEFAULT_POOL_HOST_ROOT, DEFAULT_MOUNT_ROOT)
    }

    pub fn with_roots(path: &str, host_root: &str, mount_root: &str) -> Self {
        // An in-memory test store (empty path) has no document to migrate: it
        // starts as a fresh node so route tests exercise the incomplete Easy
        // shape. Persisted stores seed on load from pool presence/the agent.
        let initial_setup = if path.is_empty() {
            Some(SetupSettings::default())
        } else {
            None
        };
        let store = Self {
            path: path.to_string(),
            host_root: host_root.trim_end_matches('/').to_string(),
            mount_root: mount_root.trim_end_matches('/').to_string(),
            inner: Mutex::new(NodeSettings {
                version: SCHEMA_VERSION,
                setup: initial_setup,
                ..Default::default()
            }),
            generation: AtomicU64::new(0),
            ups_generation: AtomicU64::new(0),
            loaded: AtomicBool::new(path.is_empty()),
            load_error: Mutex::new(None),
            #[cfg(test)]
            fail_writes: AtomicBool::new(false),
        };
        if !path.is_empty() {
            if let Err(e) = store.load() {
                tracing::warn!("could not load node settings: {e}");
            }
        }
        store
    }

    pub fn from_env() -> Self {
        Self::with_roots(
            &std::env::var("NODE_SETTINGS_PATH").unwrap_or_else(|_| DEFAULT_FILE.to_string()),
            &std::env::var("NASLOS_BUDDY_POOL_HOST_ROOT")
                .unwrap_or_else(|_| DEFAULT_POOL_HOST_ROOT.to_string()),
            &std::env::var("NASLOS_BUDDY_MOUNT_ROOT")
                .unwrap_or_else(|_| DEFAULT_MOUNT_ROOT.to_string()),
        )
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn host_root(&self) -> &str {
        &self.host_root
    }

    pub fn mount_root(&self) -> &str {
        &self.mount_root
    }

    /// Whether the persisted document was read (or seeded) successfully.
    pub fn loaded(&self) -> bool {
        self.loaded.load(Ordering::SeqCst)
    }

    pub fn load_error(&self) -> Option<String> {
        self.load_error.lock().unwrap().clone()
    }

    /// Fail closed unless the document loaded: writing would overwrite an
    /// unreadable or newer file.
    pub fn require_loaded(&self) -> Result<(), String> {
        if self.loaded() {
            Ok(())
        } else {
            Err(self
                .load_error()
                .unwrap_or_else(|| format!("node settings {} are unavailable", self.path)))
        }
    }

    /// Test-only failure injection for settings-write error paths.
    #[cfg(test)]
    pub fn set_fail_writes(&self, fail: bool) {
        self.fail_writes.store(fail, Ordering::SeqCst);
    }

    pub fn get(&self) -> NodeSettings {
        self.inner.lock().unwrap().clone()
    }

    pub fn buddy(&self) -> BuddySettings {
        self.inner.lock().unwrap().buddy.clone()
    }

    pub fn ups(&self) -> UpsSettings {
        self.inner.lock().unwrap().ups.clone()
    }

    /// Replace the UPS section. The caller supplies the credential flag
    /// (server-owned) because only the credential write can change the Secret.
    /// Validate the whole UPS section without writing anything. The caller
    /// runs this before touching the credential Secret, so a rejected PUT
    /// changes nothing.
    pub fn validate_ups(&self, mut ups: UpsSettings) -> Result<UpsSettings, UpsValidationError> {
        ups.normalize()?;
        Ok(ups)
    }

    /// Replace the UPS section of an already-normalized value.
    ///
    /// The UPS section has its own write generation (see [`Self::ups_generation`])
    /// and deliberately does **not** bump the Buddy CAS generation: that token
    /// belongs to Buddy writers, and an unrelated UPS save must not make a
    /// concurrent Buddy reconcile look stale.
    pub fn update_ups(&self, ups: UpsSettings) -> Result<(), String> {
        self.require_loaded()?;
        let ups = self.validate_ups(ups).map_err(|e| e.0)?;
        let mut current = self.inner.lock().unwrap();
        let mut candidate = current.clone();
        candidate.version = SCHEMA_VERSION;
        candidate.ups = ups;
        self.save_locked(&candidate)?;
        *current = candidate;
        self.ups_generation.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    /// The UPS-section write generation, independent of the Buddy CAS token.
    pub fn ups_generation(&self) -> u64 {
        self.ups_generation.load(Ordering::SeqCst)
    }

    /// Record whether the credential Secret currently has a username/password.
    /// Set by the settings handler after the Secret write, never by a PUT body.
    pub fn set_ups_credentials_set(&self, set: bool) -> Result<(), String> {
        self.require_loaded()?;
        let mut current = self.inner.lock().unwrap();
        if current.ups.credentials_set == set {
            return Ok(());
        }
        let mut candidate = current.clone();
        candidate.version = SCHEMA_VERSION;
        candidate.ups.credentials_set = set;
        self.save_locked(&candidate)?;
        *current = candidate;
        self.ups_generation.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    /// The current write generation, for compare-and-set writers.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// Replace the Buddy section. The write is atomic and happens before the
    /// in-memory value is swapped, so a failed write never makes memory ahead
    /// of disk.
    pub fn update_buddy(&self, buddy: BuddySettings) -> Result<(), String> {
        self.update_buddy_if(None, buddy)
            .map_err(|error| error.to_string())
    }

    /// Replace the Buddy section only when no writer has changed it since
    /// `expected_generation` (or unconditionally when it is `None`).
    ///
    /// One lock covers normalize, persist and publish, so concurrent writers
    /// cannot leave disk and memory disagreeing. A stale generation is refused
    /// before anything is written, which lets the startup reconciler stop rather
    /// than re-enable a setting an admin just disabled.
    pub fn update_buddy_if(
        &self,
        expected_generation: Option<u64>,
        mut buddy: BuddySettings,
    ) -> Result<(), UpdateError> {
        self.require_loaded().map_err(UpdateError::Failed)?;
        normalize(&mut buddy, &self.host_root, &self.mount_root);
        let mut current = self.inner.lock().unwrap();
        if let Some(expected) = expected_generation {
            if self.generation() != expected {
                return Err(UpdateError::Stale);
            }
        }
        let mut candidate = current.clone();
        candidate.version = SCHEMA_VERSION;
        candidate.buddy = buddy;
        self.save_locked(&candidate).map_err(UpdateError::Failed)?;
        *current = candidate;
        self.generation.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    /// The NetBird remote-access section (FR-NB-01).
    pub fn remote_access(&self) -> RemoteAccessSettings {
        self.inner.lock().unwrap().remote_access.clone()
    }

    /// The AI model-connection metadata section (FR-RAG-02).
    pub fn ai(&self) -> AiSettings {
        self.inner.lock().unwrap().ai.clone()
    }

    /// Replace the AI model-connection metadata section. Deliberately does not
    /// bump the Buddy CAS generation or the UPS generation: an unrelated save
    /// must not abort a reconcile. Key Secrets are written separately by the
    /// handler so the store never sees or logs a key.
    pub fn update_ai(&self, settings: AiSettings) -> Result<(), String> {
        self.require_loaded()?;
        let mut current = self.inner.lock().unwrap();
        let mut candidate = current.clone();
        candidate.version = SCHEMA_VERSION;
        candidate.ai = settings;
        self.save_locked(&candidate)?;
        *current = candidate;
        Ok(())
    }

    /// Upsert one dataset's indexing settings atomically (FR-RAG-05/06).
    pub fn update_ai_dataset(
        &self,
        settings: DatasetIndexSettings,
    ) -> Result<DatasetIndexSettings, String> {
        self.require_loaded()?;
        let normalized = normalize_dataset_index_settings(settings)?;
        let mut current = self.inner.lock().unwrap();
        let mut candidate = current.clone();
        candidate.version = SCHEMA_VERSION;
        let key = normalized.dataset.clone();
        candidate.ai.upsert_dataset(normalized)?;
        let stored = candidate
            .ai
            .datasets
            .iter()
            .find(|entry| entry.dataset == key)
            .cloned()
            .unwrap_or_default();
        self.save_locked(&candidate)?;
        *current = candidate;
        Ok(stored)
    }

    /// Remove one dataset's indexing settings (delete index flow).
    pub fn remove_ai_dataset(&self, key: &str) -> Result<bool, String> {
        self.require_loaded()?;
        let mut current = self.inner.lock().unwrap();
        let mut candidate = current.clone();
        candidate.version = SCHEMA_VERSION;
        let removed = candidate.ai.remove_dataset(key);
        if removed {
            self.save_locked(&candidate)?;
            *current = candidate;
        }
        Ok(removed)
    }

    /// Replace the NetBird remote-access section. Deliberately does not bump
    /// the Buddy CAS generation; an unrelated save must not abort a reconcile.
    pub fn update_remote_access(&self, settings: RemoteAccessSettings) -> Result<(), String> {
        self.require_loaded()?;
        let mut current = self.inner.lock().unwrap();
        let mut candidate = current.clone();
        candidate.version = SCHEMA_VERSION;
        candidate.remote_access = settings;
        self.save_locked(&candidate)?;
        *current = candidate;
        Ok(())
    }

    /// The setup section. While the persisted store has no setup record yet
    /// (the migration seed is waiting for the agent's authoritative pool
    /// listing) this is the fail-safe completed Advanced state; an in-memory
    /// test store answers the fresh incomplete Easy state.
    pub fn setup(&self) -> SetupSettings {
        self.inner.lock().unwrap().setup_state()
    }

    /// Whether a loaded persisted store still has no setup record because
    /// the migration seed is waiting for the agent's `list_pools()` answer.
    pub fn setup_seed_pending(&self) -> bool {
        self.loaded() && self.inner.lock().unwrap().setup.is_none()
    }

    /// Persist the migration seed from the agent's successful pool listing.
    /// A no-op once a setup record exists (an agent seed, an admin write or a
    /// preserved pre-migration record wins), so a late agent answer cannot
    /// overwrite setup progress.
    pub fn seed_setup_from_agent(&self, has_pool: bool) -> Result<Option<SetupSettings>, String> {
        self.require_loaded()?;
        let mut current = self.inner.lock().unwrap();
        if current.setup.is_some() {
            return Ok(None);
        }
        let mut candidate = current.clone();
        candidate.version = SCHEMA_VERSION;
        let setup = SetupSettings::seeded(has_pool, chrono::Utc::now());
        candidate.setup = Some(setup.clone());
        self.save_locked(&candidate)?;
        *current = candidate;
        Ok(Some(setup))
    }

    /// Record one guided-setup step as done or skipped. The step name is a
    /// bounded lowercase slug; the whole section is validated before writing.
    pub fn mark_setup_step(&self, step: &str, status: StepStatus) -> Result<SetupSettings, String> {
        self.require_loaded()?;
        let step = validate_step_name(step)?;
        let mut current = self.inner.lock().unwrap();
        let mut candidate = current.clone();
        candidate.version = SCHEMA_VERSION;
        let mut setup = candidate.setup_state();
        setup.steps.insert(step, status);
        candidate.setup = Some(setup.clone());
        self.save_locked(&candidate)?;
        *current = candidate;
        Ok(setup)
    }

    /// Mark setup complete (the wizard's finish or "Skip setup"). Recording the
    /// timestamp is idempotent: a second complete keeps the original instant.
    pub fn complete_setup(&self) -> Result<SetupSettings, String> {
        self.require_loaded()?;
        let mut current = self.inner.lock().unwrap();
        let mut candidate = current.clone();
        candidate.version = SCHEMA_VERSION;
        let mut setup = candidate.setup_state();
        if !setup.completed || setup.completed_at.is_none() {
            setup.completed = true;
            setup.completed_at = Some(chrono::Utc::now());
        }
        candidate.setup = Some(setup.clone());
        self.save_locked(&candidate)?;
        *current = candidate;
        Ok(setup)
    }

    /// Re-open the wizard from Settings. The default mode is kept; the steps
    /// and completion marker reset so every step can run again.
    pub fn rerun_setup(&self) -> Result<SetupSettings, String> {
        self.require_loaded()?;
        let mut current = self.inner.lock().unwrap();
        let mut candidate = current.clone();
        candidate.version = SCHEMA_VERSION;
        let mut setup = candidate.setup_state();
        setup.completed = false;
        setup.completed_at = None;
        setup.steps.clear();
        candidate.setup = Some(setup.clone());
        self.save_locked(&candidate)?;
        *current = candidate;
        Ok(setup)
    }

    pub fn server(&self) -> ServerSettings {
        self.inner.lock().unwrap().server.clone()
    }

    pub fn share_links(&self) -> ShareLinksSettings {
        self.inner.lock().unwrap().share_links.clone()
    }

    /// Replace the share-link settings section. Validation runs before any
    /// write; the caller owns the public-reach conflict checks.
    pub fn update_share_links(&self, settings: ShareLinksSettings) -> Result<(), String> {
        self.require_loaded()?;
        let settings = settings.normalize()?;
        let mut current = self.inner.lock().unwrap();
        let mut candidate = current.clone();
        candidate.version = SCHEMA_VERSION;
        candidate.share_links = settings;
        self.save_locked(&candidate)?;
        *current = candidate;
        Ok(())
    }

    /// Replace the server display name/timezone section. Validation runs
    /// before any write, and the write deliberately does not bump either Buddy
    /// or UPS generation.
    pub fn update_server(&self, settings: ServerSettings) -> Result<(), String> {
        self.require_loaded()?;
        let settings = settings.normalize()?;
        let mut current = self.inner.lock().unwrap();
        let mut candidate = current.clone();
        candidate.version = SCHEMA_VERSION;
        candidate.server = settings;
        self.save_locked(&candidate)?;
        *current = candidate;
        Ok(())
    }

    pub fn smart_selftests(&self) -> SmartSelfTestSettings {
        self.inner.lock().unwrap().smart_selftests.clone()
    }

    /// Replace the SMART self-test section. Validation runs before anything is
    /// written, so a bad `runAt` never reaches the file. This deliberately does
    /// NOT bump `generation`: that counter is Buddy's compare-and-set token, and
    /// changing it would abort the startup Buddy reconcile (`reconcile_startup`)
    /// for an unrelated schedule save.
    pub fn update_smart_selftests(&self, settings: SmartSelfTestSettings) -> Result<(), String> {
        self.require_loaded()?;
        let settings = settings.normalize()?;
        let mut current = self.inner.lock().unwrap();
        let mut candidate = current.clone();
        candidate.version = SCHEMA_VERSION;
        candidate.smart_selftests = settings;
        self.save_locked(&candidate)?;
        *current = candidate;
        Ok(())
    }

    pub fn dr(&self) -> DrSettings {
        self.inner.lock().unwrap().dr.clone()
    }

    /// Apply the client-writable schedule/target fields of `update` onto the
    /// current section **inside the lock**, leaving run state (`lastRun`,
    /// `nextRun`, `lastResult`, ...) and the escrow acknowledgements alone. A
    /// caller's stale snapshot therefore cannot revert a concurrent
    /// `record_dr_run`/`set_dr_acknowledged`. When the cadence or run-at
    /// changes, `nextRun` is recomputed so a new schedule takes effect at once.
    pub fn update_dr(&self, update: DrSettings) -> Result<(), String> {
        self.require_loaded()?;
        let run_at = update.run_at.trim().to_string();
        let cloud_destinations = normalize_list(&update.cloud_destinations);
        let buddy_receivers = normalize_list(&update.buddy_receivers);
        let mut current = self.inner.lock().unwrap();
        let mut candidate = current.clone();
        candidate.version = SCHEMA_VERSION;
        let schedule_changed =
            candidate.dr.cadence != update.cadence || candidate.dr.run_at != run_at;
        candidate.dr.enabled = update.enabled;
        candidate.dr.cloud_destinations = cloud_destinations;
        candidate.dr.buddy_receivers = buddy_receivers;
        candidate.dr.cadence = update.cadence;
        candidate.dr.run_at = run_at;
        candidate.dr.keep = update.keep;
        if schedule_changed {
            // Recompute the next slot from the new schedule immediately (so the
            // UI shows a Next run and the schedule takes effect at once). A run
            // already in flight cannot clobber this: `record_dr_run` derives its
            // next slot from the stored cadence under the same lock.
            candidate.dr.next_run = Some(crate::schedule::next_run(
                candidate.dr.cadence,
                &candidate.dr.run_at,
                chrono::Utc::now(),
            ));
        }
        self.save_locked(&candidate)?;
        *current = candidate;
        Ok(())
    }

    /// Record the outcome of one DR run, leaving the schedule/targets intact.
    pub fn record_dr_run(
        &self,
        at: chrono::DateTime<chrono::Utc>,
        targets: BTreeMap<String, String>,
        error: &str,
        manual: bool,
    ) -> Result<(), String> {
        self.require_loaded()?;
        let failed = targets.values().any(|v| v != "ok");
        let mut current = self.inner.lock().unwrap();
        let mut candidate = current.clone();
        candidate.version = SCHEMA_VERSION;
        candidate.dr.last_run = Some(at);
        // Derive the next slot from the *stored* cadence, so a schedule change
        // that landed while this run was in flight is honoured rather than the
        // old cadence's slot being restored.
        candidate.dr.next_run = Some(crate::schedule::next_run(
            candidate.dr.cadence,
            &candidate.dr.run_at,
            at,
        ));
        candidate.dr.last_result = if failed { "failed" } else { "ok" }.to_string();
        candidate.dr.last_error = if failed {
            error.to_string()
        } else {
            String::new()
        };
        candidate.dr.last_targets = targets;
        candidate.dr.last_manual = manual;
        self.save_locked(&candidate)?;
        *current = candidate;
        Ok(())
    }

    /// Mark one escrow-checklist item acknowledged (or clear it).
    pub fn set_dr_acknowledged(&self, item: &str, acknowledged: bool) -> Result<(), String> {
        self.require_loaded()?;
        let item = item.trim();
        if item.is_empty() {
            return Err("checklist item is required".to_string());
        }
        let mut current = self.inner.lock().unwrap();
        let mut candidate = current.clone();
        candidate.version = SCHEMA_VERSION;
        if acknowledged {
            candidate
                .dr
                .acknowledged
                .insert(item.to_string(), chrono::Utc::now().to_rfc3339());
        } else {
            candidate.dr.acknowledged.remove(item);
        }
        self.save_locked(&candidate)?;
        *current = candidate;
        Ok(())
    }

    fn load(&self) -> Result<(), String> {
        self.loaded.store(false, Ordering::SeqCst);
        *self.load_error.lock().unwrap() = None;
        let now = chrono::Utc::now();
        let local_pools = probe_pools(&self.mount_root);
        let exists = Path::new(&self.path).exists();
        if !exists {
            let mut seeded = Seed::from_env().document(&self.host_root, &self.mount_root);
            // A missing/unreadable pool root is fail-safe completed/advanced:
            // better to hide the wizard than to show it on an existing node.
            // A readable root (even with a directory) waits for the agent's
            // authoritative list_pools() so a stray dir on a fresh node does
            // not suppress the wizard and an unreachable agent never persists
            // completed=false.
            if local_pools == PoolPresence::Unknown {
                seeded.setup = Some(SetupSettings::seeded(true, now));
            } else {
                tracing::info!(
                    "first-run setup seed is waiting for the agent pool listing (local probe: {local_pools:?})"
                );
            }
            // Persist the seed so the next start does not re-read Helm values.
            // A failed write is not fatal for this process: keep the seeded
            // value in memory and try again next start.
            if let Err(e) = self.save_locked(&seeded) {
                tracing::warn!("could not persist the seeded node settings: {e}");
            }
            *self.inner.lock().unwrap() = seeded;
            self.loaded.store(true, Ordering::SeqCst);
            return Ok(());
        }
        let data = match std::fs::read(&self.path) {
            Ok(data) => data,
            Err(e) => {
                let message = format!(
                    "node settings {} could not be read: {e}; refusing to overwrite them",
                    self.path
                );
                *self.load_error.lock().unwrap() = Some(message.clone());
                return Err(message);
            }
        };
        let (mut settings, had_setup) = match parse_document(&data) {
            Ok(parsed) => parsed,
            Err(e) => {
                let backup = match crate::shares::backup_corrupt_store(&self.path, &data) {
                    Ok(path) => format!(" (backup saved to {})", path.display()),
                    Err(backup_err) => format!(" ({backup_err})"),
                };
                let message = format!(
                    "node settings {} are invalid: {e}{backup}; repair or replace the file before changing node settings",
                    self.path
                );
                *self.load_error.lock().unwrap() = Some(message.clone());
                return Err(message);
            }
        };
        normalize(&mut settings.buddy, &self.host_root, &self.mount_root);
        settings.version = SCHEMA_VERSION;
        // No setup record (an upgraded document, or a seed written by the web
        // upgrader): an unreadable/missing pool root is fail-safe
        // completed/advanced; otherwise the seed stays pending until the agent
        // reports its authoritative pool list. An existing setup record is
        // preserved as written.
        if !had_setup {
            if local_pools == PoolPresence::Unknown {
                settings.setup = Some(SetupSettings::seeded(true, now));
            } else {
                tracing::info!(
                    "first-run setup seed is waiting for the agent pool listing (local probe: {local_pools:?})"
                );
            }
        }
        // A migrated document is written back so the next start is a straight
        // read. The original bytes are copied aside first: a version-less
        // document that already carried a `buddy` object is valid v1 shape, and
        // must never be silently replaced without a backup.
        let migrated = data_matches(&data, &settings);
        if !migrated {
            let backup = match backup_before_rewrite(&self.path, &data) {
                Ok(path) => path,
                Err(e) => {
                    let message = format!(
                        "node settings {} are valid but could not be backed up before migration: {e}; refusing to rewrite them",
                        self.path
                    );
                    *self.load_error.lock().unwrap() = Some(message.clone());
                    return Err(message);
                }
            };
            tracing::info!(
                "backed up {} to {} before migrating it",
                self.path,
                backup.display()
            );
            if let Err(e) = self.save_locked(&settings) {
                tracing::warn!("could not persist the migrated node settings: {e}");
            }
        }
        *self.inner.lock().unwrap() = settings;
        self.loaded.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn save_locked(&self, settings: &NodeSettings) -> Result<(), String> {
        #[cfg(test)]
        if self.fail_writes.load(Ordering::SeqCst) {
            return Err("simulated node settings write failure".to_string());
        }
        if self.path.is_empty() {
            return Ok(());
        }
        let mut bytes = serde_json::to_vec_pretty(settings)
            .map_err(|e| format!("encoding node settings: {e}"))?;
        bytes.push(b'\n');
        crate::chartsrepo::write_atomic(&self.path, &bytes, 0o600, 0o750)
    }

    /// The persisted host mount for the registry's overlap guard.
    pub fn receive_host_path(&self) -> String {
        self.inner.lock().unwrap().buddy.receive_host_path.clone()
    }
}

/// Fill the server-resolved path and refuse an unrooted or unsourced value.
///
/// The dataset name is never inferred from the mountpoint here: the agent's
/// listing is the source of truth, and a mountpoint can be custom. A seed that
/// has only a host mountpoint therefore stays enabled with an empty
/// `receiveDataset` until the startup reconciler resolves it.
/// A de-duplicated, sorted, trimmed target list.
fn normalize_list(values: &[String]) -> Vec<String> {
    let mut out: Vec<String> = values
        .iter()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .collect();
    out.sort();
    out.dedup();
    out
}

fn normalize(buddy: &mut BuddySettings, host_root: &str, mount_root: &str) {
    buddy.receive_dataset = buddy.receive_dataset.trim().to_string();
    buddy.receive_host_path = buddy.receive_host_path.trim().to_string();
    buddy.receive_path = buddy.receive_path.trim().to_string();

    if buddy.receive_host_path.is_empty() {
        // With no agent-reported mountpoint there is no proven write root.
        buddy.receive_enabled = false;
        buddy.receive_path.clear();
        return;
    }
    if let Some(path) = map_rooted(&buddy.receive_host_path, host_root, mount_root) {
        buddy.receive_path = path;
    } else {
        // The persisted path is not under the fixed root: keep the values for
        // display but never let the receiver write there.
        buddy.receive_enabled = false;
        buddy.receive_path.clear();
    }
    if buddy.receive_path.is_empty() {
        buddy.receive_enabled = false;
    }
}

/// `host_root + "/" + relative` mapped under `mount_root`, rejecting `..`,
/// absolute components and empty segments.
pub fn map_rooted(host_path: &str, host_root: &str, mount_root: &str) -> Option<String> {
    let relative = relative_to_root(host_path, host_root)?;
    let mut out = PathBuf::from(mount_root);
    let relative_path = Path::new(&relative);
    if relative_path.is_absolute() || relative.is_empty() {
        return None;
    }
    for component in relative_path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            _ => return None,
        }
    }
    Some(out.to_string_lossy().into_owned())
}

/// The path relative to `root`, or `None` when it is not a strict child.
pub fn relative_to_root(path: &str, root: &str) -> Option<String> {
    let root = root.trim_end_matches('/');
    let prefix = format!("{root}/");
    let rest = path.trim_end_matches('/').strip_prefix(&prefix)?;
    if rest.is_empty()
        || rest
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return None;
    }
    Some(rest.to_string())
}

fn parse_document(data: &[u8]) -> Result<(NodeSettings, bool), String> {
    let value: serde_json::Value =
        serde_json::from_slice(data).map_err(|e| format!("not valid JSON: {e}"))?;
    let had_setup = value.get("setup").is_some_and(|setup| !setup.is_null());
    let version = match value.get("version") {
        None => 0,
        Some(raw) => {
            let Some(number) = raw.as_u64() else {
                return Err(format!(
                    "schema version must be a non-negative integer, got {raw}"
                ));
            };
            if number > u32::MAX as u64 {
                return Err(format!("schema version {number} is out of range"));
            }
            number as u32
        }
    };
    if version > SCHEMA_VERSION {
        return Err(format!(
            "schema version {version} is newer than this API supports ({SCHEMA_VERSION})"
        ));
    }
    // A missing `version` is a legacy document. If it already carries a `buddy`
    // object it is v1 shape (for example a hand-repaired file), not the flat v0
    // shape: keep it and let `load` back it up before rewriting it.
    let has_buddy = value.get("buddy").is_some();
    let migrated = match version {
        0 if has_buddy => value,
        0 => migrate_v0(value),
        // Each newer section is defaulted, so an older document loads as the
        // current version: v1 is v2 minus the SMART self-tests, v2 is v3 minus
        // the UPS client and v3 is v4 minus the DR config-backup section.
        // `load` backs the original up before rewriting it, and a future
        // version (`N+1`) is already refused above.
        1..=SCHEMA_VERSION => value,
        other => return Err(format!("unsupported schema version {other}")),
    };
    let mut settings: NodeSettings =
        serde_json::from_value(migrated).map_err(|e| format!("invalid document: {e}"))?;
    // A section that arrived from a v1 (or hand-repaired) document is filled
    // with the current defaults; a bad stored `runAt` is normalized when it
    // parses and otherwise left for the scheduler to refuse, rather than
    // failing the whole load.
    if let Ok(normalized) = settings.smart_selftests.normalize() {
        settings.smart_selftests = normalized;
    }
    settings.version = SCHEMA_VERSION;
    Ok((settings, had_setup))
}

/// What the local fixed pools mount says about existing storage. It is only a
/// fail-safe hint; the agent's `list_pools()` is the authoritative seed signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PoolPresence {
    /// At least one visible directory is present (could still be a stray host
    /// directory, so the agent confirms it before a fresh seed is persisted).
    Present,
    /// The mount root is readable and contains no visible directory (could be
    /// an existing pool whose mount has not propagated yet, so the agent
    /// confirms before persisting `completed=false`).
    Absent,
    /// The root is empty, missing or unreadable. The setup seed fails safe to
    /// completed/advanced rather than risking the wizard on an existing node.
    Unknown,
}

pub(crate) fn probe_pools(mount_root: &str) -> PoolPresence {
    let root = mount_root.trim_end_matches('/');
    if root.is_empty() {
        return PoolPresence::Unknown;
    }
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) => {
            tracing::warn!("could not read the pools mount root {root:?} for the setup seed: {e}");
            return PoolPresence::Unknown;
        }
    };
    let mut present = false;
    for entry in entries {
        match entry {
            Ok(entry) => {
                let name = entry.file_name();
                if !name.to_string_lossy().starts_with('.') && entry.path().is_dir() {
                    present = true;
                }
            }
            Err(e) => {
                tracing::warn!(
                    "could not read an entry under the pools mount root {root:?} for the setup seed: {e}"
                );
                return PoolPresence::Unknown;
            }
        }
    }
    if present {
        PoolPresence::Present
    } else {
        PoolPresence::Absent
    }
}

/// A guided-setup step name: bounded lowercase slug so a bad path parameter
/// cannot grow the persisted map without limit or hide control characters.
pub fn validate_step_name(step: &str) -> Result<String, String> {
    let step = step.trim().to_ascii_lowercase();
    if step.is_empty()
        || step.len() > 64
        || !step
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
    {
        return Err("step must be 1-64 lowercase letters, digits, '-' or '_'".to_string());
    }
    Ok(step)
}

/// Copy a document aside before a migration rewrite. The suffix is deliberately
/// distinct from `.corrupt-*`: the original is valid, just older.
fn backup_before_rewrite(path: &str, data: &[u8]) -> Result<PathBuf, String> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    for attempt in 0..100u32 {
        let suffix = if attempt == 0 {
            format!(".pre-migrate-{stamp}")
        } else {
            format!(".pre-migrate-{stamp}-{attempt}")
        };
        let backup = PathBuf::from(format!("{path}{suffix}"));
        if backup.exists() {
            continue;
        }
        std::fs::write(&backup, data).map_err(|e| format!("saving {}: {e}", backup.display()))?;
        let _ =
            std::fs::set_permissions(&backup, std::os::unix::fs::PermissionsExt::from_mode(0o600));
        return Ok(backup);
    }
    Err("could not find a free filename for the migration backup".to_string())
}

/// v0 was a flat pre-versioned document (`buddyEnabled`/`buddyReceiveHostPath`)
/// used by the earliest migration builds.
fn migrate_v0(value: serde_json::Value) -> serde_json::Value {
    let enabled = value
        .get("buddyEnabled")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let host_path = value
        .get("buddyReceiveHostPath")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    serde_json::json!({
        "version": SCHEMA_VERSION,
        "buddy": {
            "receiveEnabled": enabled,
            "receiveDataset": "",
            "receiveHostPath": host_path,
            "receivePath": "",
        }
    })
}

fn data_matches(data: &[u8], settings: &NodeSettings) -> bool {
    serde_json::from_slice::<NodeSettings>(data)
        .map(|parsed| &parsed == settings)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn open_store(dir: &tempfile::TempDir) -> Store {
        Store::with_roots(
            dir.path().join("node-settings.json").to_str().unwrap(),
            "/var/mnt",
            "/pools",
        )
    }

    fn temp_files(dir: &tempfile::TempDir) -> Vec<PathBuf> {
        std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(".tmp-"))
            })
            .collect()
    }

    #[test]
    fn a_missing_file_is_an_empty_disabled_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        assert!(store.loaded());
        assert!(!store.buddy().receive_enabled);
        assert_eq!(store.get().version, SCHEMA_VERSION);
        assert!(temp_files(&dir).is_empty());
    }

    #[test]
    fn a_legacy_document_is_migrated_backed_up_and_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-settings.json");
        std::fs::write(
            &path,
            br#"{"buddyEnabled": true, "buddyReceiveHostPath": "/var/mnt/tank/naslos-buddy"}"#,
        )
        .unwrap();
        let store = open_store(&dir);
        assert!(store.loaded());
        let buddy = store.buddy();
        assert!(buddy.receive_enabled);
        assert_eq!(buddy.receive_dataset, "", "the legacy name is not guessed");
        assert_eq!(buddy.receive_host_path, "/var/mnt/tank/naslos-buddy");
        assert_eq!(buddy.receive_path, "/pools/tank/naslos-buddy");
        let rewritten: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(rewritten["version"], SCHEMA_VERSION);
        assert_eq!(rewritten["buddy"]["receiveDataset"], "");
        let backups = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains("pre-migrate"))
            .count();
        assert_eq!(backups, 1, "a migrated document must be copied aside");
    }

    #[test]
    fn a_v1_document_gains_the_smart_selftest_section_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-settings.json");
        // A v1 document (no smartSelfTests) must load with the defaults and be
        // migrated to v2 with a backup.
        std::fs::write(
            &path,
            br#"{"version": 1, "buddy": {"receiveEnabled": false, "receiveDataset": "", "receiveHostPath": "", "receivePath": ""}}"#,
        )
        .unwrap();
        let store = open_store(&dir);
        assert!(store.loaded());
        let smart = store.smart_selftests();
        assert!(smart.enabled);
        assert!(smart.skip_standby);
        assert_eq!(smart.short_run_at, "Sun 02:00");
        assert_eq!(smart.long_run_at, "1 03:00");
        let rewritten: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(rewritten["version"], SCHEMA_VERSION);
        assert_eq!(rewritten["smartSelfTests"]["shortRunAt"], "Sun 02:00");
        let backups = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains("pre-migrate"))
            .count();
        assert_eq!(backups, 1, "a migrated v1 document must be copied aside");
    }

    #[test]
    fn updating_smart_selftests_refuses_a_bad_run_at() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        let before = store.smart_selftests();
        let bad = SmartSelfTestSettings {
            short_run_at: "Funday 02:00".into(),
            ..before.clone()
        };
        assert!(store.update_smart_selftests(bad).is_err());
        assert_eq!(
            store.smart_selftests(),
            before,
            "a refused save changes nothing"
        );

        let good = SmartSelfTestSettings {
            enabled: false,
            short_run_at: "Mon 04:30".into(),
            long_run_at: "15 05:00".into(),
            skip_standby: false,
            skip_during_scrub: false,
        };
        store.update_smart_selftests(good.clone()).unwrap();
        assert_eq!(store.smart_selftests(), good);
        // The exported projection carries the same values.
        let export = store.get().export();
        assert_eq!(export.smart_selftests.short_run_at, "Mon 04:30");
        assert!(!export.smart_selftests.skip_standby);
    }

    #[test]
    fn a_versionless_current_shape_is_kept_and_backed_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-settings.json");
        let original = br#"{"buddy": {"receiveEnabled": true, "receiveDataset": "tank/naslos-buddy", "receiveHostPath": "/var/mnt/tank/naslos-buddy", "receivePath": "/pools/tank/naslos-buddy"}}"#;
        std::fs::write(&path, original).unwrap();
        let store = open_store(&dir);
        assert!(store.loaded());
        let buddy = store.buddy();
        assert!(
            buddy.receive_enabled,
            "a version-less v1 shape must not be reset"
        );
        assert_eq!(buddy.receive_dataset, "tank/naslos-buddy");
        let backups: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains("pre-migrate"))
            .map(|entry| entry.path())
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(std::fs::read(&backups[0]).unwrap(), original);
    }

    #[test]
    fn a_v1_document_migrates_to_v4_with_an_empty_dr_section() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-settings.json");
        std::fs::write(
            &path,
            br#"{"version":1,"buddy":{"receiveEnabled":true,"receiveDataset":"tank/b","receiveHostPath":"/var/mnt/tank/b","receivePath":"/pools/tank/b"}}"#,
        )
        .unwrap();
        let store = open_store(&dir);
        assert!(store.loaded());
        assert_eq!(store.get().version, SCHEMA_VERSION);
        assert!(store.buddy().receive_enabled, "v1 Buddy state is preserved");
        let dr = store.dr();
        assert!(!dr.enabled);
        assert!(dr.targets().is_empty());
        assert!(dr.acknowledged.is_empty());
        let rewritten: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(rewritten["version"], SCHEMA_VERSION);
        assert!(rewritten["dr"].is_object(), "v4 writes the dr section");
    }

    #[test]
    fn dr_writes_persist_and_do_not_touch_the_buddy_generation() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        let before = store.generation();
        store
            .update_dr(DrSettings {
                enabled: true,
                cloud_destinations: vec![" d1 ".into(), "d1".into()],
                buddy_receivers: vec!["https://peer.example/".into()],
                keep: 3,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            store.generation(),
            before,
            "the DR section must not bump Buddy's compare-and-set token"
        );
        let dr = store.dr();
        assert_eq!(dr.cloud_destinations, vec!["d1".to_string()]);
        assert_eq!(dr.keep, 3);
        assert_eq!(
            dr.targets(),
            vec![
                "buddy:https://peer.example/".to_string(),
                "cloud:d1".to_string()
            ]
        );

        store.set_dr_acknowledged("buddy-kek", true).unwrap();
        assert!(store.dr().acknowledged.contains_key("buddy-kek"));
        store.set_dr_acknowledged("buddy-kek", false).unwrap();
        assert!(!store.dr().acknowledged.contains_key("buddy-kek"));
        assert_eq!(store.generation(), before);
    }

    #[test]
    fn updating_the_dr_schedule_merges_fields_and_recomputes_next_run() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        store
            .update_dr(DrSettings {
                enabled: true,
                cloud_destinations: vec!["d1".into()],
                cadence: crate::schedule::Cadence::Daily,
                run_at: "03:30".into(),
                keep: 5,
                ..Default::default()
            })
            .unwrap();
        // A run records state the update must not revert.
        let at = chrono::Utc::now();
        store
            .record_dr_run(
                at,
                BTreeMap::from([("cloud:d1".to_string(), "ok".to_string())]),
                "",
                false,
            )
            .unwrap();
        store.set_dr_acknowledged("buddy-kek", true).unwrap();
        // The recorded next slot is derived from the stored (daily) schedule.
        let recorded_next = store.dr().next_run.unwrap();
        assert!(recorded_next > at);
        assert_eq!(
            recorded_next.format("%H:%M").to_string(),
            "03:30",
            "the next slot comes from the stored cadence"
        );

        // The client sends a stale snapshot (its last/next run values are old)
        // with a changed cadence. The merge must keep the run state, update the
        // schedule, and recompute a fresh next slot for the new schedule.
        let mut update = store.dr();
        update.cadence = crate::schedule::Cadence::Hourly;
        update.run_at = String::new();
        update.next_run = Some(at - chrono::Duration::days(9)); // stale
        update.last_result = String::new(); // stale, must be ignored
        store.update_dr(update).unwrap();

        let dr = store.dr();
        assert_eq!(dr.cadence, crate::schedule::Cadence::Hourly);
        assert_eq!(dr.last_run, Some(at), "run state survives the update");
        assert_eq!(dr.last_result, "ok", "run result survives the update");
        // The stale slot is replaced by a fresh one computed for the new
        // schedule, so the hourly cadence takes effect immediately.
        let recomputed = dr.next_run.expect("a schedule change computes a next slot");
        assert!(recomputed > at);
        assert!(
            recomputed <= at + chrono::Duration::hours(1),
            "the new hourly slot is at most an hour out, got {recomputed}"
        );
        assert!(
            dr.acknowledged.contains_key("buddy-kek"),
            "acknowledgements survive the update"
        );
    }

    #[test]
    fn manual_runs_are_marked_and_a_later_scheduled_run_clears_the_flag() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        store
            .update_dr(DrSettings {
                enabled: true,
                buddy_receivers: vec!["https://peer.example".into()],
                ..Default::default()
            })
            .unwrap();
        let at = chrono::Utc::now();
        store
            .record_dr_run(
                at,
                BTreeMap::from([(
                    "buddy:https://peer.example".to_string(),
                    "failed".to_string(),
                )]),
                "boom",
                true,
            )
            .unwrap();
        assert!(store.dr().last_manual, "a manual run is marked as such");
        assert_eq!(store.dr().last_result, "failed");
        // A later scheduled run clears the flag.
        store
            .record_dr_run(
                at + chrono::Duration::hours(1),
                BTreeMap::from([("buddy:https://peer.example".to_string(), "ok".to_string())]),
                "",
                false,
            )
            .unwrap();
        assert!(!store.dr().last_manual);
        assert_eq!(store.dr().last_result, "ok");
    }

    #[test]
    fn a_run_completion_cannot_restore_an_old_cadences_slot() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        store
            .update_dr(DrSettings {
                enabled: true,
                buddy_receivers: vec!["https://peer.example".into()],
                cadence: crate::schedule::Cadence::Weekly,
                run_at: "Mon 03:30".into(),
                ..Default::default()
            })
            .unwrap();
        // Simulate a scheduled run that started under the weekly schedule but
        // completes after the cadence changed to hourly.
        let at = chrono::Utc::now();
        let mut update = store.dr();
        update.cadence = crate::schedule::Cadence::Hourly;
        update.run_at = String::new();
        store.update_dr(update).unwrap();
        // The in-flight run's completion derives next_run from the *stored*
        // hourly cadence, so it cannot reinstate the weekly slot.
        store
            .record_dr_run(
                at,
                BTreeMap::from([("buddy:https://peer.example".to_string(), "ok".to_string())]),
                "",
                false,
            )
            .unwrap();
        let next = store.dr().next_run.expect("next slot");
        assert!(
            next <= at + chrono::Duration::hours(1) + chrono::Duration::seconds(1),
            "next slot follows the stored hourly cadence, got {next}"
        );
    }

    #[test]
    fn the_dr_export_omits_runtime_state_and_acknowledgements() {
        let mut settings = NodeSettings {
            dr: DrSettings {
                enabled: true,
                cloud_destinations: vec!["d1".into()],
                buddy_receivers: vec!["https://peer.example".into()],
                keep: 5,
                last_result: "failed".into(),
                last_error: "boom".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        settings
            .dr
            .acknowledged
            .insert("buddy-kek".into(), "now".into());
        let export = settings.export();
        assert!(export.dr.enabled);
        assert_eq!(export.dr.keep, 5);
        let json = serde_json::to_string(&export).unwrap();
        assert!(!json.contains("acknowledged"));
        assert!(!json.contains("lastResult"));
        assert!(!json.contains("boom"));
    }

    #[test]
    fn a_newer_document_fails_closed_and_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-settings.json");
        let original = br#"{"version": 99, "buddy": {"receiveEnabled": true}}"#;
        std::fs::write(&path, original).unwrap();
        let store = open_store(&dir);
        assert!(!store.loaded());
        assert!(store.require_loaded().is_err());
        assert!(store
            .update_buddy(BuddySettings {
                receive_enabled: false,
                ..Default::default()
            })
            .is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }

    #[test]
    fn a_corrupt_document_fails_closed_and_is_backed_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-settings.json");
        std::fs::write(&path, b"{not json").unwrap();
        let store = open_store(&dir);
        assert!(!store.loaded());
        assert!(store
            .update_buddy(BuddySettings {
                receive_enabled: true,
                receive_dataset: "tank/x".into(),
                receive_host_path: "/var/mnt/tank/x".into(),
                receive_path: "/pools/tank/x".into(),
            })
            .is_err());
        let backups = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains("corrupt"))
            .count();
        assert_eq!(backups, 1, "a corrupt store must be copied aside");
    }

    #[test]
    fn update_is_atomic_and_leaves_no_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        store
            .update_buddy(BuddySettings {
                receive_enabled: true,
                receive_dataset: "tank/naslos-buddy".into(),
                receive_host_path: "/var/mnt/tank/naslos-buddy".into(),
                receive_path: "/pools/tank/naslos-buddy".into(),
            })
            .unwrap();
        assert!(store.buddy().receive_enabled);
        assert!(temp_files(&dir).is_empty());
        let raw = std::fs::read(dir.path().join("node-settings.json")).unwrap();
        assert!(serde_json::from_slice::<NodeSettings>(&raw).is_ok());
    }

    #[test]
    fn a_seed_keeps_the_mountpoint_for_agent_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let seeded = Seed {
            enabled: true,
            receive_host_path: "/var/mnt/ssd-storage/naslos-buddy".into(),
        }
        .document("/var/mnt", "/pools");
        assert!(seeded.buddy.receive_enabled);
        assert_eq!(seeded.buddy.receive_dataset, "");
        assert_eq!(seeded.buddy.receive_path, "/pools/ssd-storage/naslos-buddy");

        let path = dir.path().join("node-settings.json");
        std::fs::write(&path, serde_json::to_vec(&seeded).unwrap()).unwrap();
        let store = open_store(&dir);
        let buddy = store.buddy();
        assert!(buddy.receive_enabled);
        assert_eq!(buddy.receive_host_path, "/var/mnt/ssd-storage/naslos-buddy");

        let datasets = vec![crate::agent::Dataset {
            name: "ssd-storage/custom-name".into(),
            mountpoint: "/var/mnt/ssd-storage/naslos-buddy".into(),
            mounted: true,
            ..Default::default()
        }];
        assert_eq!(
            dataset_for_mountpoint(&datasets, &buddy.receive_host_path).as_deref(),
            Some("ssd-storage/custom-name")
        );
    }

    #[test]
    fn a_seed_outside_the_pool_root_is_disabled() {
        let seeded = Seed {
            enabled: true,
            receive_host_path: "/etc/naslos-buddy".into(),
        }
        .document("/var/mnt", "/pools");
        assert!(!seeded.buddy.receive_enabled);
        assert!(seeded.buddy.receive_path.is_empty());
    }

    #[test]
    fn a_web_upgrade_seeds_a_helm_enabled_receive_before_the_new_values_apply() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-settings.json");
        // The current release (before the upgrade) still has receive enabled.
        let current = serde_json::json!({
            "domain": "naslos.local",
            "buddy": {
                "enabled": true,
                "receiveHostPath": "/var/mnt/ssd-storage/naslos-buddy",
                "poolsHostPath": "/var/mnt",
                "poolsMountPath": "/pools",
            },
        });
        // The override rebuild deliberately drops buddy.*, so the new pack
        // renders values-installer.yaml (Buddy off). Seeding must happen from
        // the current release before the upgrade, not from that render.
        let overrides = crate::upgrade::overrides::rebuild(&current).unwrap();
        assert!(overrides.get("buddy").is_none());

        assert!(seed_from_helm_if_missing(path.to_str().unwrap(), &current).unwrap());
        let store = open_store(&dir);
        let buddy = store.buddy();
        assert!(
            buddy.receive_enabled,
            "a web upgrade lost a Helm-enabled Buddy receive"
        );
        assert_eq!(buddy.receive_host_path, "/var/mnt/ssd-storage/naslos-buddy");
        assert_eq!(buddy.receive_path, "/pools/ssd-storage/naslos-buddy");
        assert_eq!(buddy.receive_dataset, "", "the agent resolves the name");

        // The file is authoritative afterwards: a second render (Buddy off)
        // must not touch it.
        let later = serde_json::json!({
            "buddy": {"enabled": false, "receiveHostPath": ""},
        });
        assert!(!seed_from_helm_if_missing(path.to_str().unwrap(), &later).unwrap());
        assert!(open_store(&dir).buddy().receive_enabled);
    }

    #[test]
    fn a_smart_selftest_save_does_not_bump_the_buddy_generation() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        let before = store.generation();
        store
            .update_smart_selftests(SmartSelfTestSettings {
                enabled: false,
                short_run_at: "Mon 04:30".into(),
                long_run_at: "15 05:00".into(),
                skip_standby: false,
                skip_during_scrub: true,
            })
            .unwrap();
        assert_eq!(
            store.generation(),
            before,
            "a SMART save must not invalidate the Buddy reconcile token"
        );
        assert_eq!(store.smart_selftests().short_run_at, "Mon 04:30");
    }

    #[test]
    fn a_stale_generation_cannot_re_enable_after_a_disable() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        store
            .update_buddy(BuddySettings {
                receive_enabled: true,
                receive_dataset: "tank/naslos-buddy".into(),
                receive_host_path: "/var/mnt/tank/naslos-buddy".into(),
                receive_path: "/pools/tank/naslos-buddy".into(),
            })
            .unwrap();
        let snapshot = store.generation();
        store
            .update_buddy(BuddySettings {
                receive_enabled: false,
                receive_dataset: "tank/naslos-buddy".into(),
                receive_host_path: "/var/mnt/tank/naslos-buddy".into(),
                receive_path: "/pools/tank/naslos-buddy".into(),
            })
            .unwrap();
        let stale = store.update_buddy_if(
            Some(snapshot),
            BuddySettings {
                receive_enabled: true,
                receive_dataset: "tank/naslos-buddy".into(),
                receive_host_path: "/var/mnt/tank/naslos-buddy".into(),
                receive_path: "/pools/tank/naslos-buddy".into(),
            },
        );
        assert_eq!(stale, Err(UpdateError::Stale));
        assert!(
            !store.buddy().receive_enabled,
            "a stale reconciler re-enabled a disabled receiver"
        );
    }

    #[test]
    fn concurrent_writers_keep_disk_and_memory_in_sync() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-settings.json");
        let store = std::sync::Arc::new(open_store(&dir));
        let mut handles = Vec::new();
        for index in 0..8u32 {
            let store = store.clone();
            handles.push(std::thread::spawn(move || {
                store
                    .update_buddy(BuddySettings {
                        receive_enabled: index % 2 == 0,
                        receive_dataset: format!("tank/dataset-{index}"),
                        receive_host_path: format!("/var/mnt/tank/dataset-{index}"),
                        receive_path: format!("/pools/tank/dataset-{index}"),
                    })
                    .unwrap();
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let from_disk: NodeSettings =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(from_disk.buddy, store.buddy());
    }

    #[test]
    fn an_installer_upgrade_does_not_reset_a_ui_enabled_receive() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        store
            .update_buddy(BuddySettings {
                receive_enabled: true,
                receive_dataset: "tank/naslos-buddy".into(),
                receive_host_path: "/var/mnt/tank/naslos-buddy".into(),
                receive_path: "/pools/tank/naslos-buddy".into(),
            })
            .unwrap();

        // N+1 renders the installer profile (Buddy off) and rebuilds only the
        // eight installer override keys; the settings file must survive.
        let current = json!({
            "domain": "naslos.local",
            "buddy": {"enabled": false, "receiveHostPath": ""},
        });
        let overrides = crate::upgrade::overrides::rebuild(&current).unwrap();
        assert!(overrides.get("buddy").is_none());
        let reloaded = open_store(&dir);
        assert!(
            reloaded.buddy().receive_enabled,
            "an installer-profile upgrade reset a UI-enabled Buddy receive"
        );
        assert_eq!(reloaded.buddy().receive_dataset, "tank/naslos-buddy");
    }

    #[test]
    fn a_v2_smart_document_migrates_to_v3_with_a_disabled_ups_section() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-settings.json");
        // A #339 document: v2 with the SMART loop present, no UPS section.
        let original = br#"{"version": 2, "buddy": {"receiveEnabled": true, "receiveDataset": "tank/naslos-buddy", "receiveHostPath": "/var/mnt/tank/naslos-buddy", "receivePath": "/pools/tank/naslos-buddy"}, "smartSelfTests": {"enabled": false, "shortRunAt": "Mon 04:00", "longRunAt": "2 05:00", "skipStandby": false, "skipDuringScrub": true}}"#;
        std::fs::write(&path, original).unwrap();
        let store = open_store(&dir);
        assert!(store.loaded());
        // Both existing sections survive.
        assert!(store.buddy().receive_enabled);
        assert!(!store.get().smart_selftests.enabled);
        assert_eq!(store.get().smart_selftests.short_run_at, "Mon 04:00");
        // UPS is added disabled.
        assert!(!store.ups().enabled);
        let rewritten: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(rewritten["version"], SCHEMA_VERSION);
        assert_eq!(rewritten["ups"]["enabled"], false);
        assert_eq!(rewritten["smartSelfTests"]["shortRunAt"], "Mon 04:00");
    }

    #[test]
    fn a_v1_document_migrates_to_v3_with_disabled_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-settings.json");
        let original = br#"{"version": 1, "buddy": {"receiveEnabled": true, "receiveDataset": "tank/naslos-buddy", "receiveHostPath": "/var/mnt/tank/naslos-buddy", "receivePath": "/pools/tank/naslos-buddy"}}"#;
        std::fs::write(&path, original).unwrap();
        let store = open_store(&dir);
        assert!(store.loaded());
        assert!(store.buddy().receive_enabled, "v1 Buddy must survive");
        // The UPS section is added disabled, never enabled by a migration.
        let ups = store.ups();
        assert!(!ups.enabled);
        assert_eq!(ups.port, 3493);
        assert_eq!(ups.battery_percent, 20);
        assert_eq!(ups.on_battery_seconds, 300);
        // The SMART self-test section (v2) is also defaulted on.
        assert!(store.get().smart_selftests.enabled);
        let rewritten: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(rewritten["version"], SCHEMA_VERSION);
        assert_eq!(rewritten["ups"]["enabled"], false);
        assert_eq!(rewritten["smartSelfTests"]["enabled"], true);
        let backups: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains("pre-migrate"))
            .map(|entry| entry.path())
            .collect();
        assert_eq!(backups.len(), 1, "a v1→v3 rewrite must be backed up");
        assert_eq!(std::fs::read(&backups[0]).unwrap(), original);
    }

    #[test]
    fn a_v2_document_round_trips_the_ups_section() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        let mut ups = UpsSettings {
            enabled: true,
            host: "ups.lan".into(),
            port: 3493,
            ups_name: "nas".into(),
            credentials_set: true,
            shutdown_trigger: ShutdownTrigger::SecondsOnBattery,
            battery_percent: 25,
            on_battery_seconds: 120,
            graceful_vm_timeout_seconds: 60,
        };
        store.update_ups(ups.clone()).unwrap();
        let reloaded = open_store(&dir);
        assert!(reloaded.loaded());
        let loaded = reloaded.ups();
        // Credentials are server-owned: they survive as a flag, never a value.
        assert!(loaded.credentials_set);
        assert_eq!(loaded.host, "ups.lan");
        assert_eq!(loaded.shutdown_trigger, ShutdownTrigger::SecondsOnBattery);
        assert_eq!(loaded.battery_percent, 25);

        // Validation is enforced on the write path.
        ups.battery_percent = 100;
        assert!(store.update_ups(ups).is_err());
    }

    #[test]
    fn the_ups_export_carries_no_credential_signal() {
        let store = open_store(&tempfile::tempdir().unwrap());
        store
            .update_ups(UpsSettings {
                enabled: true,
                host: "ups.lan".into(),
                ups_name: "nas".into(),
                credentials_set: true,
                ..Default::default()
            })
            .unwrap();
        let export = serde_json::to_value(store.get().export()).unwrap();
        assert_eq!(export["ups"]["host"], "ups.lan");
        assert!(export["ups"].get("credentialsSet").is_none());
        assert!(export["ups"].get("username").is_none());
        assert!(export["ups"].get("password").is_none());
    }

    fn open_store_with_pool(dir: &tempfile::TempDir, pool: bool) -> (Store, std::path::PathBuf) {
        let mount = dir.path().join("pools");
        std::fs::create_dir_all(&mount).unwrap();
        if pool {
            std::fs::create_dir_all(mount.join("tank")).unwrap();
        }
        let store = Store::with_roots(
            dir.path().join("node-settings.json").to_str().unwrap(),
            "/var/mnt",
            mount.to_str().unwrap(),
        );
        (store, mount)
    }

    #[test]
    fn migration_waits_for_the_agent_and_persists_advanced_when_a_pool_exists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-settings.json");
        let original = br#"{"version": 4, "buddy": {"receiveEnabled": true, "receiveDataset": "tank/b", "receiveHostPath": "/var/mnt/tank/b", "receivePath": "/pools/tank/b"}, "dr": {"enabled": false}}"#;
        std::fs::write(&path, original).unwrap();
        let (store, _) = open_store_with_pool(&dir, true);
        assert!(store.loaded());
        // A visible directory is not persisted as proof until the agent's
        // authoritative list_pools() confirms a pool; reads fail safe.
        assert!(store.setup_seed_pending());
        let fail_safe = store.setup();
        assert!(fail_safe.completed);
        assert_eq!(fail_safe.default_mode, InterfaceMode::Advanced);
        assert!(fail_safe.completed_at.is_none());
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(raw["version"], SCHEMA_VERSION);
        assert!(
            raw.get("setup").is_none(),
            "the pending seed is not persisted as completed=false or guessed"
        );
        // The v4 file was backed up before the version rewrite.
        let backups = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains("pre-migrate"))
            .count();
        assert_eq!(backups, 1);
        // The Buddy section is still preserved across the migration.
        assert!(store.buddy().receive_enabled);

        // The agent confirms a pool: persist completed/advanced.
        let seeded = store
            .seed_setup_from_agent(true)
            .unwrap()
            .expect("the pending seed is written");
        assert!(seeded.completed);
        assert!(seeded.completed_at.is_some());
        assert_eq!(seeded.default_mode, InterfaceMode::Advanced);
        assert!(!store.setup_seed_pending());
        let rewritten: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(rewritten["setup"]["completed"], true);
        assert_eq!(rewritten["setup"]["defaultMode"], "advanced");
        assert!(rewritten["setup"]["completedAt"].is_string());
    }

    #[test]
    fn migration_waits_for_the_agent_and_seeds_fresh_easy_when_no_pool_exists() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = open_store_with_pool(&dir, false);
        assert!(store.loaded());
        assert!(store.setup_seed_pending(), "empty root waits for the agent");
        let fail_safe = store.setup();
        assert!(fail_safe.completed);
        assert_eq!(fail_safe.default_mode, InterfaceMode::Advanced);
        assert!(fail_safe.completed_at.is_none());
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("node-settings.json")).unwrap())
                .unwrap();
        assert!(
            raw.get("setup").is_none(),
            "an empty root alone never persists completed=false"
        );

        // Only the agent's empty pool listing proves a fresh node.
        let seeded = store
            .seed_setup_from_agent(false)
            .unwrap()
            .expect("the pending seed is written");
        assert!(!seeded.completed);
        assert!(seeded.completed_at.is_none());
        assert_eq!(seeded.default_mode, InterfaceMode::Easy);
        assert_eq!(store.setup(), seeded);
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("node-settings.json")).unwrap())
                .unwrap();
        assert_eq!(raw["setup"]["completed"], false);
        assert!(raw["setup"]["completedAt"].is_null());
        assert_eq!(raw["setup"]["defaultMode"], "easy");

        // A pre-v5 document with no pool also waits for the agent.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-settings.json");
        std::fs::write(
            &path,
            br#"{"version": 4, "buddy": {"receiveEnabled": false}}"#,
        )
        .unwrap();
        let (store, _) = open_store_with_pool(&dir, false);
        assert!(store.setup_seed_pending());
        store.seed_setup_from_agent(false).unwrap();
        assert_eq!(store.setup(), SetupSettings::default());
    }

    #[test]
    fn a_stray_directory_in_the_pools_root_does_not_suppress_the_fresh_seed() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = open_store_with_pool(&dir, true);
        assert!(store.setup_seed_pending());
        // The agent is authoritative: a stray host dir is not a pool, and an
        // empty pool listing still seeds a fresh node.
        store.seed_setup_from_agent(false).unwrap();
        assert!(!store.setup().completed);
        assert_eq!(store.setup().default_mode, InterfaceMode::Easy);
    }

    #[test]
    fn a_missing_or_unreadable_pools_root_seeds_completed_advanced_fail_safe() {
        // Missing mount root.
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist");
        let path = dir.path().join("node-settings.json");
        let store = Store::with_roots(
            path.to_str().unwrap(),
            "/var/mnt",
            missing.to_str().unwrap(),
        );
        assert!(store.loaded());
        assert!(!store.setup_seed_pending());
        let setup = store.setup();
        assert!(setup.completed, "a missing root fails safe to completed");
        assert_eq!(setup.default_mode, InterfaceMode::Advanced);
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(raw["setup"]["completed"], true);
        assert_eq!(raw["setup"]["defaultMode"], "advanced");

        // Unreadable mount root (a regular file yields ENOTDIR even as root).
        let dir = tempfile::tempdir().unwrap();
        let not_a_dir = dir.path().join("pools-file");
        std::fs::write(&not_a_dir, b"not a directory").unwrap();
        let path = dir.path().join("node-settings.json");
        let store = Store::with_roots(
            path.to_str().unwrap(),
            "/var/mnt",
            not_a_dir.to_str().unwrap(),
        );
        assert!(store.loaded());
        assert!(!store.setup_seed_pending());
        assert!(store.setup().completed);
        assert_eq!(store.setup().default_mode, InterfaceMode::Advanced);
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(raw["setup"]["completed"], true);
        assert_eq!(raw["setup"]["defaultMode"], "advanced");
    }

    #[test]
    fn an_existing_setup_record_is_preserved_by_migration() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-settings.json");
        let original = serde_json::json!({
            "version": SCHEMA_VERSION,
            "setup": {
                "completed": false,
                "steps": {"welcome": "done", "storage": "skipped"},
                "defaultMode": "advanced"
            }
        });
        std::fs::write(&path, serde_json::to_vec(&original).unwrap()).unwrap();
        let (store, _) = open_store_with_pool(&dir, true);
        let setup = store.setup();
        assert!(!setup.completed, "an existing record must not be re-seeded");
        assert_eq!(setup.default_mode, InterfaceMode::Advanced);
        assert_eq!(setup.steps.get("welcome"), Some(&StepStatus::Done));
        assert_eq!(setup.steps.get("storage"), Some(&StepStatus::Skipped));
        assert!(!store.setup_seed_pending());
        // Already current shape: no rewrite and no backup.
        let backups = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains("pre-migrate"))
            .count();
        assert_eq!(backups, 0);
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
            original
        );
        // A late agent seed cannot overwrite the existing record.
        assert!(store.seed_setup_from_agent(true).unwrap().is_none());
        assert!(!store.setup().completed);
    }

    #[test]
    fn a_web_upgrade_seed_without_setup_is_seeded_by_the_agent() {
        // The web upgrader writes node-settings.json before the new API runs;
        // that document must carry no setup record so the new API can seed it
        // from the agent's pool listing (an upgrade must never show the wizard).
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-settings.json");
        let values = serde_json::json!({
            "buddy": {"enabled": false, "receiveHostPath": ""},
        });
        assert!(seed_from_helm_if_missing(path.to_str().unwrap(), &values).unwrap());
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(
            raw.get("setup").is_none(),
            "the seed must not fabricate setup state"
        );
        assert_eq!(raw["version"], SCHEMA_VERSION);

        let (store, _) = open_store_with_pool(&dir, true);
        assert!(store.setup_seed_pending());
        assert!(store.setup().completed);
        assert_eq!(store.setup().default_mode, InterfaceMode::Advanced);
        store.seed_setup_from_agent(true).unwrap();
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(raw["setup"]["completed"], true);
        assert_eq!(raw["setup"]["defaultMode"], "advanced");
    }

    #[test]
    fn rerun_setup_keeps_an_advanced_default_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-settings.json");
        let original = serde_json::json!({
            "version": SCHEMA_VERSION,
            "setup": {
                "completed": true,
                "completedAt": "2026-12-18T10:00:00Z",
                "steps": {"storage": "done"},
                "defaultMode": "advanced"
            }
        });
        std::fs::write(&path, serde_json::to_vec(&original).unwrap()).unwrap();
        let (store, _) = open_store_with_pool(&dir, false);
        assert!(!store.setup_seed_pending());
        let rerun = store.rerun_setup().unwrap();
        assert!(!rerun.completed);
        assert!(rerun.completed_at.is_none());
        assert!(rerun.steps.is_empty());
        assert_eq!(
            rerun.default_mode,
            InterfaceMode::Advanced,
            "rerun must keep the node default mode, not reset to Easy"
        );
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(raw["setup"]["completedAt"].is_null());
        assert_eq!(raw["setup"]["defaultMode"], "advanced");
        assert_eq!(
            open_store_with_pool(&dir, false).0.setup().default_mode,
            InterfaceMode::Advanced
        );
    }

    #[test]
    fn setup_step_completion_and_rerun_persist_and_export() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = open_store_with_pool(&dir, false);
        // Settle the fresh-node seed first (the agent confirmed no pool).
        store.seed_setup_from_agent(false).unwrap();
        let generation = store.generation();

        let after_step = store.mark_setup_step("Storage", StepStatus::Done).unwrap();
        assert_eq!(after_step.steps.get("storage"), Some(&StepStatus::Done));
        assert!(!after_step.completed);
        store
            .mark_setup_step("folders", StepStatus::Skipped)
            .unwrap();
        assert_eq!(
            store.setup().steps.get("folders"),
            Some(&StepStatus::Skipped)
        );
        // Re-marking a step replaces its state.
        store.mark_setup_step("folders", StepStatus::Done).unwrap();
        assert_eq!(store.setup().steps.get("folders"), Some(&StepStatus::Done));

        let completed = store.complete_setup().unwrap();
        assert!(completed.completed);
        let first_at = completed
            .completed_at
            .expect("complete records a timestamp");
        // Repeating complete keeps the original timestamp.
        let again = store.complete_setup().unwrap();
        assert_eq!(again.completed_at, Some(first_at));

        // The export includes the setup section without secrets.
        let export = serde_json::to_value(store.get().export()).unwrap();
        assert_eq!(export["setup"]["completed"], true);
        assert_eq!(export["setup"]["defaultMode"], "easy");
        assert_eq!(export["setup"]["steps"]["storage"], "done");
        assert_eq!(export["setup"]["steps"]["folders"], "done");
        assert!(export["setup"]["completedAt"].is_string());

        // A restart reads the same document back.
        let reloaded = open_store_with_pool(&dir, false).0;
        assert_eq!(reloaded.setup(), completed);

        // Step writes never touch Buddy's compare-and-set generation.
        assert_eq!(store.generation(), generation);

        let rerun = store.rerun_setup().unwrap();
        assert!(!rerun.completed);
        assert!(rerun.completed_at.is_none());
        assert!(rerun.steps.is_empty());
        assert_eq!(rerun.default_mode, InterfaceMode::Easy);
        assert!(!open_store_with_pool(&dir, false).0.setup().completed);

        assert!(
            store.mark_setup_step("", StepStatus::Done).is_err(),
            "an empty step name is refused"
        );
        assert!(
            store
                .mark_setup_step("bad step!", StepStatus::Done)
                .is_err(),
            "a non-slug step name is refused"
        );
    }

    #[test]
    fn a_v5_document_gains_server_settings_losslessly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-settings.json");
        let original = serde_json::json!({
            "version": 5,
            "buddy": {
                "receiveEnabled": true,
                "receiveDataset": "tank/buddy",
                "receiveHostPath": "/var/mnt/tank/buddy",
                "receivePath": "/pools/tank/buddy"
            },
            "ups": {
                "enabled": true,
                "host": "ups.lan",
                "port": 3493,
                "upsName": "nas",
                "batteryPercent": 25,
                "onBatterySeconds": 120,
                "gracefulVmTimeoutSeconds": 60
            },
            "smartSelfTests": {
                "enabled": false,
                "shortRunAt": "Mon 04:00",
                "longRunAt": "2 05:00",
                "skipStandby": false,
                "skipDuringScrub": true
            },
            "dr": {
                "enabled": true,
                "cloudDestinations": ["dest-1"],
                "buddyReceivers": ["https://peer.example"],
                "cadence": "daily",
                "runAt": "04:15",
                "keep": 4
            },
            "setup": {
                "completed": true,
                "completedAt": "2026-12-18T10:00:00Z",
                "steps": {"welcome": "done", "storage": "skipped"},
                "defaultMode": "advanced"
            }
        });
        let bytes = serde_json::to_vec(&original).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        let (store, _) = open_store_with_pool(&dir, true);
        assert!(store.loaded());
        assert_eq!(store.get().version, SCHEMA_VERSION);
        // The new server/ai sections start empty and every older section survives.
        assert_eq!(store.server(), ServerSettings::default());
        assert_eq!(store.ai(), AiSettings::default());
        assert!(store.buddy().receive_enabled);
        assert_eq!(store.buddy().receive_dataset, "tank/buddy");
        assert!(store.ups().enabled);
        assert_eq!(store.ups().ups_name, "nas");
        assert!(!store.smart_selftests().enabled);
        assert_eq!(store.smart_selftests().short_run_at, "Mon 04:00");
        assert!(store.dr().enabled);
        assert_eq!(store.dr().keep, 4);
        assert_eq!(store.dr().run_at, "04:15");
        assert!(store.setup().completed);
        assert_eq!(
            store.setup().steps.get("storage"),
            Some(&StepStatus::Skipped)
        );
        let rewritten: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(rewritten["version"], SCHEMA_VERSION);

        assert_eq!(rewritten["server"]["displayName"], "");
        assert_eq!(rewritten["server"]["timezone"], "");
        let backups = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains("pre-migrate"))
            .count();
        assert_eq!(backups, 1, "a migrated v5 document must be copied aside");
        let backup = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .find(|p| p.to_string_lossy().contains("pre-migrate"))
            .unwrap();
        assert_eq!(std::fs::read(backup).unwrap(), bytes);

        store
            .update_server(ServerSettings {
                display_name: "  Family NAS  ".into(),
                timezone: " Europe/Berlin ".into(),
            })
            .unwrap();
        let reloaded = open_store_with_pool(&dir, true).0;
        assert_eq!(reloaded.server().display_name, "Family NAS");
        assert_eq!(reloaded.server().timezone, "Europe/Berlin");
        // No rewrite on a current document, so no second backup appears.
        let backups = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains("pre-migrate"))
            .count();
        assert_eq!(backups, 1);
    }

    #[test]
    fn server_settings_are_validated_and_exported() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        let before = store.server();
        for bad in [
            ServerSettings {
                display_name: "x".repeat(MAX_SERVER_DISPLAY_NAME + 1),
                timezone: String::new(),
            },
            ServerSettings {
                display_name: "bad\nname".into(),
                timezone: String::new(),
            },
            ServerSettings {
                display_name: String::new(),
                timezone: "Europe/Berlin; rm -rf /".into(),
            },
            ServerSettings {
                display_name: String::new(),
                timezone: "/absolute".into(),
            },
            ServerSettings {
                display_name: String::new(),
                timezone: "Europe//Berlin".into(),
            },
        ] {
            assert!(store.update_server(bad).is_err());
            assert_eq!(store.server(), before, "a refused save changes nothing");
        }
        store
            .update_server(ServerSettings {
                display_name: "Home".into(),
                timezone: "Etc/GMT+2".into(),
            })
            .unwrap();
        assert_eq!(store.server().display_name, "Home");
        assert_eq!(store.server().timezone, "Etc/GMT+2");
        let export = serde_json::to_value(store.get().export()).unwrap();
        assert_eq!(export["server"]["displayName"], "Home");
        assert_eq!(export["server"]["timezone"], "Etc/GMT+2");
        // An empty timezone is allowed (UTC default).
        store
            .update_server(ServerSettings {
                display_name: String::new(),
                timezone: String::new(),
            })
            .unwrap();
        assert_eq!(store.server(), ServerSettings::default());
        assert_eq!(store.ai(), AiSettings::default());
    }

    #[test]
    fn rooted_mapping_rejects_traversal() {
        assert_eq!(
            map_rooted("/var/mnt/tank/x", "/var/mnt", "/pools").as_deref(),
            Some("/pools/tank/x")
        );
        assert!(map_rooted("/var/mnt/../etc", "/var/mnt", "/pools").is_none());
        assert!(map_rooted("/etc/passwd", "/var/mnt", "/pools").is_none());
        assert!(map_rooted("/var/mnt", "/var/mnt", "/pools").is_none());
        assert!(relative_to_root("/var/mntx/y", "/var/mnt").is_none());
    }
    #[test]
    fn remote_access_defaults_and_persists_without_touching_buddy_generation() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        let defaults = store.remote_access();
        assert!(!defaults.enabled);
        assert_eq!(defaults.management_url, DEFAULT_NETBIRD_MANAGEMENT_URL);
        assert!(defaults.last_apply.is_none());
        let generation = store.generation();
        let applied_at = chrono::Utc::now();
        store
            .update_remote_access(RemoteAccessSettings {
                management_url: "https://mgmt.example.com:8443".into(),
                enabled: true,
                last_apply: Some(applied_at),
            })
            .unwrap();
        assert_eq!(store.generation(), generation);
        let reloaded = open_store(&dir).remote_access();
        assert!(reloaded.enabled);
        assert_eq!(reloaded.management_url, "https://mgmt.example.com:8443");
        assert_eq!(reloaded.last_apply, Some(applied_at));
        let raw = std::fs::read_to_string(dir.path().join("node-settings.json")).unwrap();
        assert!(raw.contains("remoteAccess"));
        assert!(!raw.to_ascii_lowercase().contains("setupkey"));
    }
    #[test]
    fn a_v5_document_migrates_to_v8_with_remote_access_server_and_share_link_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-settings.json");
        let original = serde_json::json!({
            "version": 5,
            "buddy": {
                "receiveEnabled": true,
                "receiveDataset": "tank/buddy",
                "receiveHostPath": "/var/mnt/tank/buddy",
                "receivePath": "/pools/tank/buddy"
            },
            "ups": {"enabled": true, "host": "ups.lan", "upsName": "nas"},
            "smartSelfTests": {"enabled": true, "shortRunAt": "03:00", "longRunAt": "04:00"},
            "dr": {"enabled": true, "keep": 4},
            "setup": {"completed": true, "steps": {"storage": "done"}, "defaultMode": "advanced"}
        });
        let bytes = serde_json::to_vec(&original).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        let store = open_store(&dir);
        assert!(store.loaded());
        assert_eq!(store.get().version, SCHEMA_VERSION);
        let remote = store.remote_access();
        assert!(!remote.enabled);
        assert_eq!(remote.management_url, DEFAULT_NETBIRD_MANAGEMENT_URL);
        assert!(remote.last_apply.is_none());
        let server = store.server();
        assert_eq!(server, ServerSettings::default());
        assert!(store.buddy().receive_enabled);
        assert_eq!(store.buddy().receive_dataset, "tank/buddy");
        assert!(store.ups().enabled);
        assert_eq!(store.ups().host, "ups.lan");
        assert!(store.smart_selftests().enabled);
        assert_eq!(store.smart_selftests().short_run_at, "03:00");
        assert!(store.dr().enabled);
        assert_eq!(store.dr().keep, 4);
        let setup = store.setup();
        assert!(setup.completed);
        assert_eq!(setup.default_mode, InterfaceMode::Advanced);
        assert_eq!(setup.steps.get("storage"), Some(&StepStatus::Done));
        let rewritten: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(rewritten["version"], SCHEMA_VERSION);

        assert_eq!(
            rewritten["remoteAccess"]["managementUrl"],
            DEFAULT_NETBIRD_MANAGEMENT_URL
        );
        assert_eq!(rewritten["server"]["displayName"], "");
        assert_eq!(rewritten["server"]["timezone"], "");
        assert_eq!(rewritten["remoteAccess"]["enabled"], false);
        assert_eq!(rewritten["shareLinks"]["enabled"], false);
        assert_eq!(rewritten["shareLinks"]["publicReach"], false);
        assert_eq!(
            rewritten["shareLinks"]["maxExpiryDays"],
            DEFAULT_SHARE_MAX_EXPIRY_DAYS
        );
        assert_eq!(store.share_links(), ShareLinksSettings::default());
        let backups: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains("pre-migrate"))
            .collect();
        assert_eq!(backups.len(), 1, "the v5 document must be backed up");
        assert_eq!(std::fs::read(backups[0].path()).unwrap(), bytes);
    }

    #[test]
    fn a_v6_document_keeps_remote_access_and_gains_server_defaults_on_v7_migration() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-settings.json");
        let original = serde_json::json!({
            "version": 6,
            "buddy": {
                "receiveEnabled": true,
                "receiveDataset": "tank/buddy",
                "receiveHostPath": "/var/mnt/tank/buddy",
                "receivePath": "/pools/tank/buddy"
            },
            "remoteAccess": {
                "enabled": true,
                "managementUrl": "https://netbird.example"
            },
            "setup": {
                "completed": true,
                "completedAt": "2026-12-18T10:00:00Z",
                "steps": {"welcome": "done", "server": "done"},
                "defaultMode": "easy"
            }
        });
        let bytes = serde_json::to_vec(&original).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        let store = open_store(&dir);
        assert!(store.loaded());
        assert_eq!(SCHEMA_VERSION, 9);
        assert_eq!(store.get().version, SCHEMA_VERSION);

        assert_eq!(store.server(), ServerSettings::default());
        assert_eq!(store.ai(), AiSettings::default());
        let remote = store.remote_access();
        assert!(remote.enabled);
        assert_eq!(remote.management_url, "https://netbird.example");
        assert!(remote.last_apply.is_none());
        assert!(store.buddy().receive_enabled);
        assert_eq!(store.buddy().receive_dataset, "tank/buddy");
        let setup = store.setup();
        assert!(setup.completed);
        assert_eq!(setup.default_mode, InterfaceMode::Easy);
        assert_eq!(setup.steps.get("welcome"), Some(&StepStatus::Done));
        assert_eq!(setup.steps.get("server"), Some(&StepStatus::Done));
        let rewritten: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(rewritten["version"], SCHEMA_VERSION);

        assert_eq!(rewritten["server"]["displayName"], "");
        assert_eq!(rewritten["server"]["timezone"], "");
        assert_eq!(rewritten["remoteAccess"]["enabled"], true);
        assert_eq!(
            rewritten["remoteAccess"]["managementUrl"],
            "https://netbird.example"
        );
        let backups: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains("pre-migrate"))
            .collect();
        assert_eq!(backups.len(), 1, "the v6 document must be backed up");
        assert_eq!(std::fs::read(backups[0].path()).unwrap(), bytes);
    }
    #[test]
    fn share_links_default_off_and_validate_settings() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        assert_eq!(store.share_links(), ShareLinksSettings::default());
        assert!(!store.share_links().enabled);
        assert!(!store.share_links().public_reach);
        assert_eq!(store.share_links().max_expiry_days, 90);
        assert!(store
            .update_share_links(ShareLinksSettings {
                enabled: true,
                public_reach: false,
                max_expiry_days: 30,
            })
            .is_ok());
        assert_eq!(store.share_links().max_expiry_days, 30);
        assert!(store
            .update_share_links(ShareLinksSettings {
                enabled: true,
                public_reach: false,
                max_expiry_days: 0,
            })
            .is_err());
        assert!(store
            .update_share_links(ShareLinksSettings {
                enabled: false,
                public_reach: true,
                max_expiry_days: 90,
            })
            .is_err());
        // The share section survives a reload and the schema bump persists.
        let reloaded = open_store(&dir);
        assert!(reloaded.share_links().enabled);
        assert_eq!(reloaded.share_links().max_expiry_days, 30);
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("node-settings.json")).unwrap())
                .unwrap();
        assert_eq!(raw["version"], SCHEMA_VERSION);
        assert_eq!(raw["shareLinks"]["enabled"], true);
    }

    #[test]
    fn ai_section_migrates_from_v7_roundtrips_without_keys_and_preserves_rollback_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-settings.json");
        let original = serde_json::json!({
            "version": 7,
            "buddy": {"receiveEnabled": false, "receiveDataset": "tank/buddy"},
            "server": {"displayName": "Home", "timezone": "Etc/GMT+2"},
            "remoteAccess": {"enabled": false, "managementUrl": "https://netbird.example"},
            "setup": {"completed": true, "steps": {}, "defaultMode": "advanced"}
        });
        let bytes = serde_json::to_vec(&original).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        let store = open_store(&dir);
        assert!(store.loaded());
        assert_eq!(SCHEMA_VERSION, 9);
        assert_eq!(store.get().version, 9);
        assert_eq!(store.ai(), AiSettings::default());
        assert_eq!(store.server().display_name, "Home");
        // The pre-migrate copy is the v7 document, which is the documented
        // rollback artifact (the N-1 build refuses a version newer than 7).
        let backups: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains("pre-migrate"))
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(std::fs::read(backups[0].path()).unwrap(), bytes);
        let backup: serde_json::Value =
            serde_json::from_slice(&std::fs::read(backups[0].path()).unwrap()).unwrap();
        assert_eq!(backup["version"], 7);
        assert!(backup.get("ai").is_none());

        let generation = store.generation();
        let connection = AiConnection {
            id: "aic-test".into(),
            name: "OpenAI".into(),
            provider: AiProvider::Openai,
            base_url: "https://api.openai.com/v1".into(),
            embedding_model: "text-embedding-3-small".into(),
            embedding_dimension: Some(1536),
            answer_model: "gpt-6-luna".into(),
            private_network: false,
            enabled: true,
            has_api_key: true,
        };
        store
            .update_ai(AiSettings {
                connections: vec![connection.clone()],
                datasets: Vec::new(),
            })
            .unwrap();
        assert_eq!(
            store.generation(),
            generation,
            "AI metadata must not touch the Buddy CAS generation"
        );
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("\"ai\""));
        assert!(raw.contains("aic-test"));
        assert!(!raw.contains("apiKey"));
        assert!(!raw.contains("sk-"));

        // Export carries metadata without keys or the server-owned hasApiKey flag.
        let export = serde_json::to_value(store.get().export()).unwrap();
        assert_eq!(export["ai"]["connections"][0]["id"], "aic-test");
        assert_eq!(export["ai"]["connections"][0]["provider"], "openai");
        assert!(export["ai"]["connections"][0].get("hasApiKey").is_none());
        assert!(export["ai"]["connections"][0].get("apiKey").is_none());

        // Export round-trips into the importer's strict record.
        let record: crate::server::config_import::NodeSettingsAiRecord = serde_json::from_value(
            serde_json::json!({ "connections": export["ai"]["connections"] }),
        )
        .unwrap();
        assert_eq!(record.connections.len(), 1);
        assert_eq!(record.connections[0].name, "OpenAI");
        // An import carrying a key is refused (keys are write-only and never imported).
        let with_key = serde_json::json!({
            "connections": [{
                "id": "aic-test", "name": "OpenAI", "provider": "openai",
                "baseUrl": "https://api.openai.com/v1",
                "embeddingModel": "text-embedding-3-small", "embeddingDimension": 1536,
                "answerModel": "gpt-6-luna", "privateNetwork": false, "enabled": true,
                "apiKey": "sk-must-not-import"
            }]
        });
        assert!(
            serde_json::from_value::<crate::server::config_import::NodeSettingsAiRecord>(with_key)
                .is_err()
        );

        let reloaded = open_store(&dir);
        assert_eq!(reloaded.ai().connections, vec![connection]);
    }

    #[test]
    fn a_v8_document_without_ai_section_defaults_and_newer_versions_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-settings.json");
        let minimal = serde_json::json!({"version": 8});
        std::fs::write(&path, serde_json::to_vec(&minimal).unwrap()).unwrap();
        let store = open_store(&dir);
        assert!(store.loaded());
        assert_eq!(store.ai(), AiSettings::default());

        let future = serde_json::json!({"version": 10, "ai": {"connections": []}});
        std::fs::write(&path, serde_json::to_vec(&future).unwrap()).unwrap();
        let store = open_store(&dir);
        assert!(!store.loaded());
        assert!(store.load_error().unwrap_or_default().contains("newer"));
        assert!(store.update_ai(AiSettings::default()).is_err());
        // The unreadable newer file was not overwritten.
        let on_disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(on_disk["version"], 10);
    }
    #[test]
    fn a_v9_document_roundtrips_dataset_indexing_settings_without_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-settings.json");
        let original = serde_json::json!({
            "version": 9,
            "setup": {"completed": true, "steps": {}, "defaultMode": "advanced"},
            "ai": {
                "connections": [{
                    "id": "aic-1", "name": "OpenAI", "provider": "openai",
                    "baseUrl": "https://api.openai.com/v1",
                    "embeddingModel": "text-embedding-3-small",
                    "embeddingDimension": 1536, "answerModel": "gpt-6-luna",
                    "privateNetwork": false, "enabled": true, "hasApiKey": true
                }],
                "datasets": [{
                    "dataset": "g-docs", "enabled": false,
                    "embeddingConnectionId": "aic-1",
                    "embeddingModel": "text-embedding-3-small",
                    "ocrLanguages": ["eng"],
                    "excludedFolders": [],
                    "maxFileBytes": 52428800
                }]
            }
        });
        std::fs::write(&path, serde_json::to_vec(&original).unwrap()).unwrap();
        let store = open_store(&dir);
        assert!(store.loaded(), "{:?}", store.load_error());
        assert_eq!(store.ai().datasets.len(), 1);
        assert_eq!(store.ai().datasets[0].dataset, "g-docs");
        assert_eq!(store.ai().datasets[0].ocr_languages, vec!["eng"]);
        assert_eq!(
            store.ai().datasets[0].max_file_bytes,
            DEFAULT_INDEX_MAX_FILE_BYTES
        );
        // No rewrite for an already-current document, so no backup appears.
        let backups = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains("pre-migrate"))
            .count();
        assert_eq!(backups, 0);
    }

    #[test]
    fn v8_document_migrates_to_v9_with_empty_datasets_and_rollback_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-settings.json");
        let original = serde_json::json!({
            "version": 8,
            "buddy": {"receiveEnabled": false, "receiveDataset": "tank/buddy"},
            "server": {"displayName": "Home", "timezone": "Etc/GMT+2"},
            "shareLinks": {"enabled": true, "publicReach": false, "maxExpiryDays": 30},
            "ai": {"connections": [{
                "id": "aic-1", "name": "OpenAI", "provider": "openai",
                "baseUrl": "https://api.openai.com/v1",
                "embeddingModel": "text-embedding-3-small",
                "embeddingDimension": 1536, "answerModel": "",
                "privateNetwork": false, "enabled": true
            }]}
        });
        let bytes = serde_json::to_vec(&original).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        let store = open_store(&dir);
        assert!(store.loaded(), "{:?}", store.load_error());
        assert_eq!(store.get().version, 9);
        assert!(store.ai().datasets.is_empty());
        assert_eq!(store.ai().connections.len(), 1);
        assert!(store.share_links().enabled);
        assert_eq!(store.server().display_name, "Home");
        let rewritten: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(rewritten["version"], 9);
        assert_eq!(rewritten["ai"]["datasets"], serde_json::json!([]));
        let backup = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .find(|path| path.to_string_lossy().contains("pre-migrate"))
            .expect("the v8 document must be backed up for rollback");
        let backup_value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&backup).unwrap()).unwrap();
        assert_eq!(backup_value["version"], 8);
        assert!(backup_value["ai"].get("datasets").is_none());
    }

    #[test]
    fn invalid_schema_version_fields_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        for (raw, needle) in [
            (r#"{"version":"9"}"#, "non-negative integer"),
            (r#"{"version":-1}"#, "non-negative integer"),
            (r#"{"version":1.5}"#, "non-negative integer"),
            (r#"{"version":4294967296}"#, "out of range"),
        ] {
            let path = dir.path().join("node-settings.json");
            std::fs::write(&path, raw).unwrap();
            let store = Store::new(path.to_str().unwrap());
            assert!(!store.loaded(), "{raw} must not load");
            let error = store.load_error().expect("load error recorded");
            assert!(error.contains(needle), "{raw}: {error}");
        }
        // A missing version is still a legacy document and loads.
        let path = dir.path().join("legacy.json");
        std::fs::write(&path, r#"{"buddy":{"receiveEnabled":true}}"#).unwrap();
        let legacy = Store::new(path.to_str().unwrap());
        assert!(legacy.loaded(), "{:?}", legacy.load_error());
    }

    #[test]
    fn unknown_dataset_index_and_consent_fields_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        for (raw, name) in [
            (
                r#"{"version":9,"ai":{"datasets":[{"dataset":"g1","enabled":true,"unexpectedField":true}]}}"#,
                "dataset index",
            ),
            (
                r#"{"version":9,"ai":{"datasets":[{"dataset":"g1","enabled":true,"cloudConsent":{"provider":"openai","unexpectedField":true}}]}}"#,
                "cloud consent",
            ),
        ] {
            let path = dir.path().join(format!("{}.json", name.replace(' ', "-")));
            std::fs::write(&path, raw).unwrap();
            let store = Store::new(path.to_str().unwrap());
            assert!(!store.loaded(), "{name} unknown field must be rejected");
            let error = store.load_error().expect("load error recorded");
            assert!(error.contains("unknown field"), "{name}: {error}");
        }
    }

    #[test]
    fn dataset_index_settings_are_normalized_validated_and_persisted_with_consent() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        let mut settings = DatasetIndexSettings {
            dataset: " g-docs ".into(),
            enabled: true,
            embedding_connection_id: "aic-1".into(),
            embedding_model: "text-embedding-3-small".into(),
            ocr_languages: vec!["ENG".into(), "ukr".into(), "eng".into()],
            excluded_folders: vec![" /Private/ ".into(), "Archive/old/".into()],
            max_file_bytes: 10 * 1024 * 1024,
            monthly_token_cap: Some(100_000),
            cloud_consent: Some(CloudConsent {
                provider: AiProvider::Openai,
                connection_id: "aic-1".into(),
                dataset: String::new(),
                dataset_name: "Docs".into(),
                accepted_at: Some(chrono::Utc::now()),
            }),
            ..Default::default()
        };
        let stored = store.update_ai_dataset(settings.clone()).unwrap();
        assert_eq!(stored.dataset, "g-docs");
        assert_eq!(stored.ocr_languages, vec!["eng", "ukr"]);
        assert_eq!(stored.excluded_folders, vec!["Archive/old", "Private"]);
        let consent = stored.cloud_consent.clone().unwrap();
        assert_eq!(consent.dataset, "g-docs");
        assert_eq!(consent.provider, AiProvider::Openai);
        // Round-trips through disk and export without keys.
        let reloaded = open_store(&dir);
        assert_eq!(reloaded.ai().datasets, vec![stored.clone()]);
        let export = serde_json::to_string(&store.get().export()).unwrap();
        assert!(export.contains("g-docs"));
        assert!(export.contains("monthlyTokenCap"));
        assert!(!export.contains("apiKey"));
        assert!(!export.contains("sk-"));

        // Validation refusals leave the stored settings unchanged.
        settings.ocr_languages = vec!["klingon".into()];
        assert!(store.update_ai_dataset(settings.clone()).is_err());
        settings.ocr_languages = vec!["eng".into()];
        settings.excluded_folders = vec!["../escape".into()];
        assert!(store.update_ai_dataset(settings.clone()).is_err());
        settings.excluded_folders = vec![".naslos".into()];
        assert!(store.update_ai_dataset(settings.clone()).is_err());
        settings.excluded_folders.clear();
        settings.max_file_bytes = 10;
        assert!(store.update_ai_dataset(settings.clone()).is_err());
        settings.max_file_bytes = 10 * 1024 * 1024;
        settings.monthly_token_cap = Some(0);
        assert!(store.update_ai_dataset(settings).is_err());
        assert_eq!(store.ai().datasets, vec![stored]);

        assert!(store.remove_ai_dataset("g-docs").unwrap());
        assert!(store.ai().datasets.is_empty());
    }
}
