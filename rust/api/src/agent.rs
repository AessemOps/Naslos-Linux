//! Typed HTTP client for the naslos-agent DaemonSet (port of
//! `api/internal/agent`).
//!
//! The agent runs one pod per node (hostNetwork :9090, fronted by the headless
//! `naslos-agent` Service) and executes `zpool`/`zfs` via `chroot /host`. The
//! API uses this client to implement `/api/volumes/zfs`, `/api/datasets` and
//! the shares apply path.

use serde::{Deserialize, Serialize};

/// Used when `AGENT_BASE_URL` is unset; `{}` is the namespace.
pub const DEFAULT_BASE_URL_PATTERN: &str = "https://naslos-agent.{}.svc.cluster.local:9090";

/// Total deadline for ordinary (JSON) agent calls. Covers slow operations
/// (wipefs + `zpool create` on real spinning disks).
pub const DEFAULT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

/// Connection deadline shared by both clients. A host that accepts nothing
/// must fail fast instead of consuming the whole stream budget.
pub const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Idle deadline for `zfs send`/`receive` bodies: the longest gap tolerated
/// between two body chunks. It is **not** a total deadline (SEC-2026-D9): a
/// multi-hour backup that keeps making progress must keep running.
pub const DEFAULT_STREAM_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// Env override for the stream idle deadline, in seconds.
pub const STREAM_IDLE_TIMEOUT_ENV: &str = "AGENT_STREAM_IDLE_TIMEOUT_SECS";

/// An agent-side failure carrying the upstream HTTP status so the API handler
/// can forward 503 (degraded, no ZFS on host) instead of collapsing everything
/// into 500.
#[derive(Debug, Clone)]
pub struct AgentError {
    pub status: u16,
    pub message: String,
}

impl std::fmt::Display for AgentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "agent: {}", self.message)
    }
}

impl std::error::Error for AgentError {}

/// The agent emits `null` for `disks` when a pool's member list cannot be read
/// (the field mirrors Go's no-`omitempty` slice). `#[serde(default)]` alone
/// only covers a *missing* field, so `null` would fail the whole response.
fn deserialize_vec_or_null<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<Vec<String>>::deserialize(deserializer)?.unwrap_or_default())
}

/// A ZFS pool (mirrors the agent's `Pool` JSON shape).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Pool {
    pub name: String,
    pub size: String,
    pub alloc: String,
    pub free: String,
    pub health: String,
    #[serde(default)]
    pub topology: String,
    #[serde(default, deserialize_with = "deserialize_vec_or_null")]
    pub disks: Vec<String>,
    #[serde(default)]
    pub mountpoint: String,
    /// Exact pool fragmentation percent (`zpool list -p -o fragmentation`);
    /// absent when ZFS cannot report it, never synthesized (FR-RPT-05).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fragmentation_percent: Option<f64>,
}

/// `POST /api/v1/pools` request.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreatePoolRequest {
    pub name: String,
    pub topology: String,
    pub disks: Vec<String>,
    #[serde(default)]
    pub cache: String,
    #[serde(default)]
    pub options: std::collections::HashMap<String, String>,
}

/// The agent's pool-create report. `partial` means the pool exists but a
/// follow-up property/step failed; `repair` names the commands an operator
/// (or a retry) must apply.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreatePoolResult {
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub partial: bool,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub repair: Vec<String>,
}

/// A ZFS dataset (mirrors the agent's `Dataset` JSON shape).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Dataset {
    pub name: String,
    #[serde(default)]
    pub used: String,
    #[serde(default)]
    pub avail: String,
    #[serde(default)]
    pub refer: String,
    #[serde(default)]
    pub mountpoint: String,
    #[serde(default, rename = "usedBytes")]
    pub used_bytes: i64,
    /// Exact dataset `refer` bytes: this dataset's own space, excluding
    /// snapshots and children. A `refquota` applies to this value (FR-ALT-11).
    #[serde(default, rename = "referencedBytes")]
    pub referenced_bytes: i64,
    #[serde(default)]
    pub mounted: bool,
    /// `zfs get encryption`: `off` for an unencrypted dataset, else the cipher.
    #[serde(default)]
    pub encryption: String,
    /// `zfs get keystatus`: `none`, `unavailable` (locked) or `available`.
    #[serde(default)]
    pub keystatus: String,
    /// The dataset whose key this dataset uses.
    #[serde(default, rename = "encryptionRoot")]
    pub encryption_root: String,
    /// `zfs get keyformat`: `raw` or `passphrase` (`-` when unencrypted). The
    /// UI uses this to prompt for a passphrase instead of reading a Secret.
    #[serde(default, rename = "keyFormat")]
    pub key_format: String,
    /// `zfs get origin`: `dataset@snapshot` when this dataset is a clone.
    #[serde(default)]
    pub origin: String,
    /// ZFS's stable object GUID (destroy and key-deletion binding).
    #[serde(default)]
    pub guid: String,
    /// `zfs get acltype` for this dataset (`posix`, `off` or `nfsv4`), so a
    /// mixed ACL tree is visible (FR-ACL-08).
    #[serde(default)]
    pub acltype: String,
    /// Exact dataset `quota` in bytes when one is set. `None` means no quota
    /// (FR-ALT-12). Absent from older agents, which never quota-alert.
    #[serde(
        default,
        rename = "quotaBytes",
        skip_serializing_if = "Option::is_none"
    )]
    pub quota_bytes: Option<u64>,
    /// Exact dataset `refquota` in bytes when one is set (FR-ALT-12).
    #[serde(
        default,
        rename = "refquotaBytes",
        skip_serializing_if = "Option::is_none"
    )]
    pub refquota_bytes: Option<u64>,
}

/// A validated Buddy receive dataset (`POST /api/v1/buddy/store`):
/// `mountpoint` is the host path; `relative` is that path under `/var/mnt`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BuddyStore {
    pub dataset: String,
    pub mountpoint: String,
    pub relative: String,
}

/// The agent's encryption state for one dataset.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EncryptionStatus {
    pub name: String,
    #[serde(default)]
    pub encryption: String,
    #[serde(default)]
    pub keystatus: String,
    #[serde(default, rename = "encryptionRoot")]
    pub encryption_root: String,
    /// `zfs get keyformat`: `raw` or `passphrase`.
    #[serde(default, rename = "keyFormat")]
    pub key_format: String,
    #[serde(default)]
    pub mounted: bool,
}

impl EncryptionStatus {
    pub fn is_encrypted(&self) -> bool {
        !self.encryption.is_empty() && self.encryption != "off" && self.encryption != "-"
    }

    /// Whether the dataset key is wrapped by an operator passphrase.
    pub fn is_passphrase(&self) -> bool {
        self.key_format == "passphrase"
    }
}

/// One POSIX id's usage and quota, as the agent reports it (FR-QUO). Ids are
/// numeric because neither the agent nor the node has NSS/LDAP resolution.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaEntry {
    #[serde(default)]
    pub id: u32,
    #[serde(default, rename = "usedBytes")]
    pub used_bytes: u64,
    #[serde(default, rename = "quotaBytes")]
    pub quota_bytes: Option<u64>,
}

/// The agent's quota listing for one dataset: user and group spaces.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DatasetQuotas {
    #[serde(default)]
    pub dataset: String,
    #[serde(default)]
    pub users: Vec<QuotaEntry>,
    #[serde(default)]
    pub groups: Vec<QuotaEntry>,
}

/// A ZFS zvol (mirrors the agent's `Zvol` JSON shape).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Zvol {
    pub name: String,
    #[serde(default)]
    pub volsize: String,
    #[serde(default, rename = "volsizeBytes")]
    pub volsize_bytes: i64,
    #[serde(default)]
    pub volblocksize: String,
    #[serde(default)]
    pub compression: String,
    #[serde(default)]
    pub used: String,
    #[serde(default)]
    pub avail: String,
    #[serde(default)]
    pub refer: String,
    #[serde(default)]
    pub encryption: String,
    #[serde(default, rename = "encryptionRoot")]
    pub encryption_root: String,
}

/// An importable pool.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImportablePool {
    pub name: String,
    pub state: String,
    pub topology: String,
    #[serde(default, deserialize_with = "deserialize_vec_or_null")]
    pub disks: Vec<String>,
}

/// Structured pool health.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PoolHealth {
    pub name: String,
    pub state: String,
    pub scan: String,
    pub errors: String,
    #[serde(default)]
    pub config: Vec<PoolDevice>,
    #[serde(default, rename = "ioStats")]
    pub io_stats: PoolIoStats,
    /// RAIDZ expansion progress (FR-STO-12), absent unless `zpool status`
    /// reported an `expand:` block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expand: Option<PoolExpand>,
    /// The pool's `special` (metadata) vdev, when it has one. `config` holds
    /// only data vdevs, so the UI reads this to disable "Add Special Vdev".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub special: Option<PoolDevice>,
    /// The pool's hot spares, each with its `AVAIL`/`INUSE` state (FR-STO-13).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spares: Vec<PoolDevice>,
    /// The pool's separate log (SLOG/ZIL) vdevs (FR-STO-15).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub logs: Vec<PoolDevice>,
    /// The pool's cache (L2ARC) vdevs, classified apart from the data tree so
    /// they are never a replace/mirror target (FR-STO-16).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub caches: Vec<PoolDevice>,
    /// The pool's `dedup` vdevs, likewise not data vdevs (FR-STO-16).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dedup: Vec<PoolDevice>,
    /// Parsed `scan:` block for a running/finished scrub or resilver (FR-STO-16).
    #[serde(
        default,
        rename = "scanStatus",
        skip_serializing_if = "Option::is_none"
    )]
    pub scan_status: Option<PoolScan>,
}

/// The pool's `naslos:spare-autoreplace` opt-in (FR-STO-13).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct PoolAutoReplace {
    #[serde(default)]
    pub enabled: bool,
}

/// The `scan:` block of `zpool status` (mirrors the agent's `PoolScan`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolScan {
    #[serde(default)]
    pub function: String,
    #[serde(default)]
    pub state: String,
    #[serde(default, rename = "inProgress")]
    pub in_progress: bool,
    #[serde(default)]
    pub percent: String,
    #[serde(default)]
    pub rate: String,
    #[serde(default)]
    pub remaining: String,
    #[serde(default)]
    pub detail: String,
}

/// The `expand:` block of `zpool status` (mirrors the agent's `PoolExpand`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolExpand {
    #[serde(default)]
    pub vdev: String,
    #[serde(default)]
    pub state: String,
    #[serde(default, rename = "inProgress")]
    pub in_progress: bool,
    #[serde(default)]
    pub copied: String,
    #[serde(default)]
    pub total: String,
    #[serde(default)]
    pub percent: String,
    #[serde(default)]
    pub rate: String,
    #[serde(default)]
    pub remaining: String,
    #[serde(default)]
    pub detail: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PoolDevice {
    pub name: String,
    pub state: String,
    pub read: String,
    pub write: String,
    pub cksum: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<PoolDevice>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PoolIoStats {
    #[serde(default, rename = "readOps")]
    pub read_ops: String,
    #[serde(default, rename = "writeOps")]
    pub write_ops: String,
    #[serde(default, rename = "readBW")]
    pub read_bw: String,
    #[serde(default, rename = "writeBW")]
    pub write_bw: String,
}

/// SMART data for one whole disk (mirrors the agent's `SmartInfo`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SmartInfo {
    #[serde(default)]
    pub available: bool,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub health: String,
    #[serde(default, rename = "temperatureC")]
    pub temperature_c: Option<i64>,
    #[serde(default, rename = "powerOnHours")]
    pub power_on_hours: Option<u64>,
    #[serde(default, rename = "wearPercent")]
    pub wear_percent: Option<u8>,
    #[serde(default, rename = "reallocatedSectors")]
    pub reallocated_sectors: Option<u64>,
    #[serde(default, rename = "pendingSectors")]
    pub pending_sectors: Option<u64>,
    #[serde(default, rename = "uncorrectableSectors")]
    pub uncorrectable_sectors: Option<u64>,
    #[serde(default, rename = "mediaErrors")]
    pub media_errors: Option<u64>,
    #[serde(default, rename = "errorCount")]
    pub error_count: Option<u64>,
    #[serde(default)]
    pub standby: bool,
    #[serde(default)]
    pub message: String,
}

/// A disk's ZFS vdev state/error counters (mirrors the agent's
/// `ZfsDiskHealth`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ZfsDiskHealth {
    pub pool: String,
    pub vdev: String,
    pub state: String,
    #[serde(rename = "readErrors")]
    pub read_errors: u64,
    #[serde(rename = "writeErrors")]
    pub write_errors: u64,
    #[serde(rename = "cksumErrors")]
    pub cksum_errors: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiskHealth {
    pub device: String,
    #[serde(default)]
    pub smart: SmartInfo,
    #[serde(default)]
    pub zfs: Option<ZfsDiskHealth>,
}

/// The agent's `/api/v1/disks/health` payload.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiskHealthReport {
    #[serde(rename = "smartctlAvailable")]
    pub smartctl_available: bool,
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub disks: Vec<DiskHealth>,
}

/// The fixed SMART self-test kinds (FR-DHK-07). A closed enum so the API and
/// the agent agree and no caller string reaches `smartctl`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SelfTestKind {
    Short,
    Long,
}

impl SelfTestKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SelfTestKind::Short => "short",
            SelfTestKind::Long => "long",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "short" => Some(SelfTestKind::Short),
            "long" => Some(SelfTestKind::Long),
            _ => None,
        }
    }
}

/// One self-test log entry (mirrors the agent's `SelfTestEntry`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfTestEntry {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub passed: bool,
    #[serde(default)]
    pub hours: Option<u64>,
    #[serde(default)]
    pub result: String,
}

/// The agent's `GET /api/v1/disks/selftest` payload.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SelfTestLog {
    #[serde(default)]
    pub available: bool,
    #[serde(default, rename = "inProgress")]
    pub in_progress: bool,
    #[serde(default, rename = "remainingPercent")]
    pub remaining_percent: Option<u8>,
    #[serde(default)]
    pub entries: Vec<SelfTestEntry>,
    #[serde(default)]
    pub message: String,
}

/// The agent's `POST /api/v1/disks/selftest` acknowledgement.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SelfTestStart {
    #[serde(default)]
    pub started: bool,
    #[serde(default, rename = "skippedStandby")]
    pub skipped_standby: bool,
    #[serde(default)]
    pub message: String,
}

/// The desired share configuration pushed to the node.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SharesConfigRequest {
    #[serde(rename = "sambaConf")]
    pub samba_conf: String,
    #[serde(rename = "ganeshaConf")]
    pub ganesha_conf: String,
    #[serde(rename = "sambaUsers")]
    pub samba_users: String,
    #[serde(rename = "nssPasswd")]
    pub nss_passwd: String,
    #[serde(rename = "nssGroup")]
    pub nss_group: String,
    #[serde(rename = "nssShadow")]
    pub nss_shadow: String,
    pub revision: String,
    #[serde(rename = "shareCount")]
    pub share_count: i32,
}

/// The agent's report of what it applied on the host.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SharesConfigStatus {
    pub applied: bool,
    pub revision: String,
    #[serde(rename = "sambaConfPath")]
    pub samba_conf_path: String,
    #[serde(rename = "ganeshaConfPath")]
    pub ganesha_conf_path: String,
    #[serde(rename = "smbShareCount")]
    pub smb_share_count: i32,
    #[serde(rename = "nfsExportCount")]
    pub nfs_export_count: i32,
    #[serde(default)]
    pub messages: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

/// Resolve the stream idle deadline from `AGENT_STREAM_IDLE_TIMEOUT_SECS`.
/// A missing, unparsable, or zero value falls back to the default (and warns
/// for the latter two, so a typo does not silently disable the guard).
fn stream_idle_timeout_from_env() -> std::time::Duration {
    let Ok(raw) = std::env::var(STREAM_IDLE_TIMEOUT_ENV) else {
        return DEFAULT_STREAM_IDLE_TIMEOUT;
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return DEFAULT_STREAM_IDLE_TIMEOUT;
    }
    match raw.parse::<u64>() {
        Ok(secs) if secs > 0 => std::time::Duration::from_secs(secs),
        _ => {
            tracing::warn!(
                "{STREAM_IDLE_TIMEOUT_ENV}={raw:?} is not a positive integer; using {}s",
                DEFAULT_STREAM_IDLE_TIMEOUT.as_secs()
            );
            DEFAULT_STREAM_IDLE_TIMEOUT
        }
    }
}

/// A thin HTTP client for one agent endpoint.
pub struct Client {
    base_url: String,
    token: String,
    /// Ordinary calls: a total deadline (`DEFAULT_TIMEOUT`).
    http: reqwest::Client,
    /// Streaming calls: no total deadline, only connect + per-read idle
    /// (`DEFAULT_STREAM_IDLE_TIMEOUT`). Using `http` for a long `zfs send`
    /// silently truncated the backup after 180 s.
    stream_http: reqwest::Client,
    /// Destructive host mutations (wipe/create/destroy/receive/rollback): only
    /// a connect deadline. An HTTP timeout must never cancel a wipe or destroy
    /// halfway through (R-045).
    mutation_http: reqwest::Client,
}

impl Client {
    /// Build the base URL from `AGENT_BASE_URL`, else the in-cluster pattern
    /// using `NASLOS_NAMESPACE` (default `naslos`).
    pub fn base_url_from_env() -> String {
        if let Ok(v) = std::env::var("AGENT_BASE_URL") {
            if !v.is_empty() {
                return v.trim_end_matches('/').to_string();
            }
        }
        let ns = std::env::var("NASLOS_NAMESPACE").unwrap_or_else(|_| "naslos".to_string());
        DEFAULT_BASE_URL_PATTERN.replace("{}", &ns)
    }

    /// Build from the environment: base URL, `AGENT_TOKEN`, `AGENT_CA_FILE`.
    /// An unreadable or empty CA file is an error rather than a silent fallback
    /// to the system roots (fail closed, PF-M5).
    pub fn from_env() -> Result<Self, String> {
        let base = Self::base_url_from_env();
        let token = std::env::var("AGENT_TOKEN").unwrap_or_default();
        let ca_file = std::env::var("AGENT_CA_FILE").unwrap_or_default();
        Self::new(&base, &token, &ca_file)
    }

    /// Create a client for `base_url` with a pinned CA. An HTTPS agent URL
    /// without a CA is refused: falling back to the system roots would accept
    /// any publicly trusted certificate for the in-cluster name (PF-M5).
    pub fn new(base_url: &str, token: &str, ca_file: &str) -> Result<Self, String> {
        Self::with_timeouts(
            base_url,
            token,
            ca_file,
            DEFAULT_TIMEOUT,
            stream_idle_timeout_from_env(),
        )
    }

    /// Build both clients with explicit deadlines. Public so tests can use
    /// short values; production goes through `new`/`from_env`.
    pub fn with_timeouts(
        base_url: &str,
        token: &str,
        ca_file: &str,
        total: std::time::Duration,
        stream_idle: std::time::Duration,
    ) -> Result<Self, String> {
        if base_url.starts_with("https://") && ca_file.trim().is_empty() {
            return Err(
                "AGENT_CA_FILE is required for an https agent URL; refusing to use the system roots"
                    .to_string(),
            );
        }
        let http = Self::builder(ca_file)?
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(total)
            .build()
            .map_err(|e| format!("building the agent HTTP client: {e}"))?;
        // No `.timeout()` here: reqwest applies a total deadline to the body
        // too, which would cut long `zfs send`/`receive` streams. `read_timeout`
        // is a per-read idle deadline, so slow-but-progressing backups survive
        // and a stalled peer still fails.
        let stream_http = Self::builder(ca_file)?
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(stream_idle)
            .build()
            .map_err(|e| format!("building the agent streaming HTTP client: {e}"))?;
        // No total deadline (not even a read deadline): a pool wipe or a
        // recursive destroy that runs for minutes must reach a deterministic
        // result, not a client-side abort that leaves an unknown state.
        let mutation_http = Self::builder(ca_file)?
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .map_err(|e| format!("building the agent mutation HTTP client: {e}"))?;
        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            token: token.to_string(),
            http,
            stream_http,
            mutation_http,
        })
    }

    /// Shared TLS setup: a pinned CA, never the system roots when a CA is
    /// supplied, and optional mTLS client certificate (`AGENT_TLS_CLIENT_CERT`
    /// + `AGENT_TLS_CLIENT_KEY`).
    fn builder(ca_file: &str) -> Result<reqwest::ClientBuilder, String> {
        let mut builder = reqwest::Client::builder();
        if !ca_file.is_empty() {
            let pem = std::fs::read(ca_file)
                .map_err(|e| format!("reading the agent CA {ca_file}: {e}"))?;
            let cert = reqwest::Certificate::from_pem(&pem).map_err(|e| {
                format!("the agent CA {ca_file} contains no usable certificate: {e}")
            })?;
            // Verify against that CA only.
            builder = builder
                .tls_built_in_root_certs(false)
                .add_root_certificate(cert);
        }
        let client_cert = std::env::var("AGENT_TLS_CLIENT_CERT").unwrap_or_default();
        let client_key = std::env::var("AGENT_TLS_CLIENT_KEY").unwrap_or_default();
        if client_cert.trim().is_empty() != client_key.trim().is_empty() {
            return Err(
                "AGENT_TLS_CLIENT_CERT and AGENT_TLS_CLIENT_KEY must be set together".to_string(),
            );
        }
        if !client_cert.trim().is_empty() {
            let mut combined = std::fs::read(client_cert.trim())
                .map_err(|e| format!("reading agent client cert {client_cert}: {e}"))?;
            combined.push(b'\n');
            let key = std::fs::read(client_key.trim())
                .map_err(|e| format!("reading agent client key {client_key}: {e}"))?;
            combined.extend_from_slice(&key);
            let identity = reqwest::Identity::from_pem(&combined)
                .map_err(|e| format!("parsing agent mTLS client identity: {e}"))?;
            builder = builder.identity(identity);
        }
        Ok(builder)
    }

    /// The bearer token is applied per request (so streaming paths cannot forget
    /// it).
    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.authorize(self.http.request(method, self.url(path)))
    }

    /// Like `request`, but on the streaming client (idle deadline only).
    fn stream_request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.authorize(self.stream_http.request(method, self.url(path)))
    }

    /// Like `request`, but with no total deadline (host mutations only).
    fn mutation_request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.authorize(self.mutation_http.request(method, self.url(path)))
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    fn authorize(&self, rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if self.token.is_empty() {
            rb
        } else {
            rb.bearer_auth(&self.token)
        }
    }

    /// Perform a request, decode a JSON body into `T` on success. Agent errors
    /// are surfaced as `AgentError` with the upstream status.
    async fn do_json<T: serde::de::DeserializeOwned>(
        &self,
        rb: reqwest::RequestBuilder,
    ) -> Result<T, AgentError> {
        let resp = rb.send().await.map_err(|e| AgentError {
            status: 0,
            message: format!("contacting agent at {}: {e}", self.base_url),
        })?;
        let status = resp.status().as_u16();
        let body = resp.bytes().await.map_err(|e| AgentError {
            status: 0,
            message: format!("reading agent response: {e}"),
        })?;

        if !(200..300).contains(&status) {
            let raw = String::from_utf8_lossy(&body);
            let mut msg = raw.trim().to_string();
            if let Ok(payload) =
                serde_json::from_slice::<std::collections::HashMap<String, String>>(&body)
            {
                if let Some(inner) = payload.get("error") {
                    if !inner.is_empty() {
                        msg = inner.clone();
                    }
                }
            }
            return Err(AgentError {
                status,
                message: msg,
            });
        }

        if body.iter().all(|b| b.is_ascii_whitespace()) {
            return serde_json::from_slice(b"null").map_err(|e| AgentError {
                status: 0,
                message: format!("decoding agent response: {e}"),
            });
        }
        serde_json::from_slice(&body).map_err(|e| AgentError {
            status: 0,
            message: format!("decoding agent response: {e}"),
        })
    }

    /// A request whose successful response body is ignored.
    async fn do_empty(&self, rb: reqwest::RequestBuilder) -> Result<(), AgentError> {
        self.do_json::<serde_json::Value>(rb).await.map(|_| ())
    }

    // ---- Pools ----------------------------------------------------------

    pub async fn list_pools(&self) -> Result<Vec<Pool>, AgentError> {
        let pools: Vec<Pool> = self
            .do_json(self.request(reqwest::Method::GET, "/api/v1/pools"))
            .await?;
        Ok(pools)
    }

    /// Strict listing for guards and guided setup: fails if any pool's
    /// `zpool status`/member read fails, and includes each active pool's
    /// topology.
    pub async fn list_pools_strict(&self) -> Result<Vec<Pool>, AgentError> {
        let pools: Vec<Pool> = self
            .do_json(self.request(reqwest::Method::GET, "/api/v1/pools?strict=true"))
            .await?;
        Ok(pools)
    }

    pub async fn create_pool(
        &self,
        req: &CreatePoolRequest,
    ) -> Result<CreatePoolResult, AgentError> {
        self.do_json(
            self.mutation_request(reqwest::Method::POST, "/api/v1/pools")
                .json(req),
        )
        .await
    }

    /// `force` maps to `zpool destroy -f`; the agent also requires
    /// `confirm` to repeat the pool name.
    pub async fn delete_pool(&self, name: &str, force: bool) -> Result<(), AgentError> {
        let path = format!("/api/v1/pools/{name}?confirm={name}&force={force}");
        self.do_empty(self.mutation_request(reqwest::Method::DELETE, &path))
            .await
    }

    /// Raw `zpool status` output (`{"status": "..."}`).
    pub async fn pool_status(&self, name: &str) -> Result<String, AgentError> {
        let payload: std::collections::HashMap<String, String> = self
            .do_json(self.request(reqwest::Method::GET, &format!("/api/v1/pools/{name}")))
            .await?;
        Ok(payload.get("status").cloned().unwrap_or_default())
    }

    pub async fn pool_health(&self, name: &str) -> Result<PoolHealth, AgentError> {
        self.do_json(self.request(reqwest::Method::GET, &format!("/api/v1/pools/{name}")))
            .await
    }

    /// Per-disk SMART + ZFS health. The agent returns 200 with
    /// `smartctlAvailable:false` when SMART is unsupported, so this is only an
    /// error when the agent itself is unreachable or degraded.
    pub async fn disk_health(&self) -> Result<DiskHealthReport, AgentError> {
        self.do_json(self.request(reqwest::Method::GET, "/api/v1/disks/health"))
            .await
    }

    /// Start a SMART short/long self-test on a whole disk (FR-DHK-07). The agent
    /// validates the device path and refuses anything but a closed kind.
    pub async fn start_self_test(
        &self,
        device: &str,
        kind: SelfTestKind,
        skip_standby: bool,
    ) -> Result<SelfTestStart, AgentError> {
        self.do_json(
            self.mutation_request(reqwest::Method::POST, "/api/v1/disks/selftest")
                .json(&serde_json::json!({
                    "device": device,
                    "kind": kind.as_str(),
                    "skipStandby": skip_standby,
                })),
        )
        .await
    }

    /// Read the SMART self-test log for one whole disk.
    pub async fn self_test_log(&self, device: &str) -> Result<SelfTestLog, AgentError> {
        let path = format!("/api/v1/disks/selftest?device={device}");
        self.do_json(self.request(reqwest::Method::GET, &path))
            .await
    }

    pub async fn list_importable_pools(&self) -> Result<Vec<ImportablePool>, AgentError> {
        let pools: Vec<ImportablePool> = self
            .do_json(self.request(reqwest::Method::GET, "/api/v1/pools/import"))
            .await?;
        Ok(pools)
    }

    pub async fn import_pool(
        &self,
        name: &str,
        force: bool,
        confirm: &str,
    ) -> Result<(), AgentError> {
        self.do_empty(
            self.mutation_request(reqwest::Method::POST, "/api/v1/pools/import")
                .json(&serde_json::json!({
                    "name": name,
                    "force": force,
                    "confirm": confirm,
                })),
        )
        .await
    }

    pub async fn add_pool_vdev(
        &self,
        pool: &str,
        topology: &str,
        disks: &[String],
        force: bool,
    ) -> Result<(), AgentError> {
        self.do_empty(
            self.mutation_request(
                reqwest::Method::POST,
                &format!("/api/v1/pools/{pool}/devices"),
            )
            .json(&serde_json::json!({
                "disks": disks, "topology": topology, "force": force
            })),
        )
        .await
    }

    /// Attach one disk to an existing top-level RAIDZ vdev (FR-STO-12).
    pub async fn expand_raidz_vdev(
        &self,
        pool: &str,
        vdev: &str,
        disk: &str,
        force: bool,
    ) -> Result<(), AgentError> {
        self.do_empty(
            self.mutation_request(
                reqwest::Method::POST,
                &format!("/api/v1/pools/{pool}/raidz/expand"),
            )
            .json(&serde_json::json!({
                "vdev": vdev, "disk": disk, "force": force
            })),
        )
        .await
    }

    /// Add a hot spare (`zpool add <pool> spare <disk>`, FR-STO-13).
    pub async fn add_pool_spare(
        &self,
        pool: &str,
        disk: &str,
        force: bool,
    ) -> Result<(), AgentError> {
        self.do_empty(
            self.mutation_request(
                reqwest::Method::POST,
                &format!("/api/v1/pools/{pool}/spares"),
            )
            .json(&serde_json::json!({ "disk": disk, "force": force })),
        )
        .await
    }

    /// Remove an idle hot spare (`zpool remove <pool> <disk>`, FR-STO-13).
    pub async fn remove_pool_spare(&self, pool: &str, disk: &str) -> Result<(), AgentError> {
        self.do_empty(
            self.mutation_request(
                reqwest::Method::DELETE,
                &format!("/api/v1/pools/{pool}/spares"),
            )
            .json(&serde_json::json!({ "disk": disk })),
        )
        .await
    }

    /// Add an L2ARC read cache device (`zpool add <pool> cache <disk>`).
    pub async fn add_pool_cache(
        &self,
        pool: &str,
        disk: &str,
        force: bool,
    ) -> Result<(), AgentError> {
        self.do_empty(
            self.mutation_request(
                reqwest::Method::POST,
                &format!("/api/v1/pools/{pool}/cache"),
            )
            .json(&serde_json::json!({ "disk": disk, "force": force })),
        )
        .await
    }

    /// Remove an L2ARC read cache device (`zpool remove <pool> <disk>`).
    pub async fn remove_pool_cache(&self, pool: &str, disk: &str) -> Result<(), AgentError> {
        self.do_empty(
            self.mutation_request(
                reqwest::Method::DELETE,
                &format!("/api/v1/pools/{pool}/cache"),
            )
            .json(&serde_json::json!({ "disk": disk })),
        )
        .await
    }

    /// Read current ZFS ARC size and `zfs_arc_max` limit.
    pub async fn get_zfs_arc(&self) -> Result<serde_json::Value, AgentError> {
        self.do_json(self.request(reqwest::Method::GET, "/api/v1/zfs/arc"))
            .await
    }

    /// Update `/sys/module/zfs/parameters/zfs_arc_max` on the host.
    pub async fn set_zfs_arc_max(&self, max_bytes: u64) -> Result<serde_json::Value, AgentError> {
        self.do_json(
            self.mutation_request(reqwest::Method::PUT, "/api/v1/zfs/arc")
                .json(&serde_json::json!({ "maxBytes": max_bytes })),
        )
        .await
    }

    /// Read a pool's `naslos:spare-autoreplace` opt-in (FR-STO-13).
    pub async fn spare_autoreplace(&self, pool: &str) -> Result<PoolAutoReplace, AgentError> {
        let value: serde_json::Value = self
            .do_json(self.request(
                reqwest::Method::GET,
                &format!("/api/v1/pools/{pool}/spare-autoreplace"),
            ))
            .await?;
        Ok(PoolAutoReplace {
            enabled: value
                .get("enabled")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
        })
    }

    /// Set a pool's `naslos:spare-autoreplace` opt-in (FR-STO-13).
    pub async fn set_spare_autoreplace(&self, pool: &str, enabled: bool) -> Result<(), AgentError> {
        self.do_empty(
            self.mutation_request(
                reqwest::Method::PUT,
                &format!("/api/v1/pools/{pool}/spare-autoreplace"),
            )
            .json(&serde_json::json!({ "enabled": enabled })),
        )
        .await
    }

    /// Add one disk as a separate log (SLOG/ZIL) vdev
    /// (`zpool add <pool> log <disk>`, FR-STO-15).
    pub async fn add_pool_log(
        &self,
        pool: &str,
        disk: &str,
        force: bool,
    ) -> Result<(), AgentError> {
        self.do_empty(
            self.mutation_request(reqwest::Method::POST, &format!("/api/v1/pools/{pool}/log"))
                .json(&serde_json::json!({ "disk": disk, "force": force })),
        )
        .await
    }

    /// Remove a plain log vdev (`zpool remove <pool> <log>`, FR-STO-15).
    pub async fn remove_pool_log(&self, pool: &str, disk: &str) -> Result<(), AgentError> {
        self.do_empty(
            self.mutation_request(
                reqwest::Method::DELETE,
                &format!("/api/v1/pools/{pool}/log"),
            )
            .json(&serde_json::json!({ "disk": disk })),
        )
        .await
    }

    /// Add a mirrored special vdev (`zpool add <pool> special mirror …`,
    /// FR-STO-14).
    pub async fn add_pool_special(
        &self,
        pool: &str,
        disks: &[String],
        confirm: &str,
    ) -> Result<(), AgentError> {
        self.do_empty(
            self.mutation_request(
                reqwest::Method::POST,
                &format!("/api/v1/pools/{pool}/special"),
            )
            .json(&serde_json::json!({ "disks": disks, "confirm": confirm })),
        )
        .await
    }

    /// Replace a failed member with a whole disk (or itself in place):
    /// `zpool replace [-f] <pool> <old> <new>` (FR-STO-16).
    pub async fn replace_pool_disk(
        &self,
        pool: &str,
        old: &str,
        new: &str,
        force: bool,
    ) -> Result<(), AgentError> {
        self.do_empty(
            self.mutation_request(
                reqwest::Method::POST,
                &format!("/api/v1/pools/{pool}/replace"),
            )
            .json(&serde_json::json!({ "old": old, "new": new, "force": force })),
        )
        .await
    }

    /// Take a member offline (`zpool offline [-t] <pool> <device>`, FR-STO-16).
    pub async fn offline_pool_disk(
        &self,
        pool: &str,
        disk: &str,
        temporary: bool,
    ) -> Result<(), AgentError> {
        self.do_empty(
            self.mutation_request(
                reqwest::Method::POST,
                &format!("/api/v1/pools/{pool}/offline"),
            )
            .json(&serde_json::json!({ "disk": disk, "temporary": temporary })),
        )
        .await
    }

    /// Bring a member online (`zpool online [-e] <pool> <device>`, FR-STO-16).
    pub async fn online_pool_disk(
        &self,
        pool: &str,
        disk: &str,
        expand: bool,
    ) -> Result<(), AgentError> {
        self.do_empty(
            self.mutation_request(
                reqwest::Method::POST,
                &format!("/api/v1/pools/{pool}/online"),
            )
            .json(&serde_json::json!({ "disk": disk, "expand": expand })),
        )
        .await
    }

    /// Attach a whole disk to a mirror (`zpool attach [-f] <pool> <vdev>
    /// <disk>`, FR-STO-16).
    pub async fn attach_pool_disk(
        &self,
        pool: &str,
        vdev: &str,
        disk: &str,
        force: bool,
    ) -> Result<(), AgentError> {
        self.do_empty(
            self.mutation_request(
                reqwest::Method::POST,
                &format!("/api/v1/pools/{pool}/attach"),
            )
            .json(&serde_json::json!({ "vdev": vdev, "disk": disk, "force": force })),
        )
        .await
    }

    /// Detach a disk from a mirror (`zpool detach <pool> <device>`, FR-STO-16).
    pub async fn detach_pool_disk(&self, pool: &str, disk: &str) -> Result<(), AgentError> {
        self.do_empty(
            self.mutation_request(
                reqwest::Method::POST,
                &format!("/api/v1/pools/{pool}/detach"),
            )
            .json(&serde_json::json!({ "disk": disk })),
        )
        .await
    }

    // ---- Datasets -------------------------------------------------------

    pub async fn list_datasets(&self) -> Result<Vec<Dataset>, AgentError> {
        let datasets: Vec<Dataset> = self
            .do_json(self.request(reqwest::Method::GET, "/api/v1/datasets"))
            .await?;
        Ok(datasets)
    }

    /// Validate a Buddy receive dataset and make its root writable by the API
    /// user. Returns the host mountpoint and its path relative to `/var/mnt`;
    /// the API maps that onto its fixed read-write pools mount.
    pub async fn prepare_buddy_store(&self, dataset: &str) -> Result<BuddyStore, AgentError> {
        self.do_json(
            self.mutation_request(reqwest::Method::POST, "/api/v1/buddy/store")
                .json(&serde_json::json!({ "dataset": dataset })),
        )
        .await
    }

    pub async fn create_dataset(
        &self,
        pool: &str,
        name: &str,
        options: &std::collections::HashMap<String, String>,
    ) -> Result<(), AgentError> {
        self.do_empty(
            self.mutation_request(
                reqwest::Method::POST,
                &format!("/api/v1/datasets/{}", escape_component(pool)),
            )
            .json(&serde_json::json!({ "name": name, "options": options })),
        )
        .await
    }

    /// Create an encrypted dataset. The raw key travels only in the
    /// authenticated JSON body; it is never placed in the URL or a header.
    pub async fn create_dataset_with_key(
        &self,
        pool: &str,
        name: &str,
        options: &std::collections::HashMap<String, String>,
        key: &[u8],
    ) -> Result<(), AgentError> {
        self.do_empty(
            self.mutation_request(
                reqwest::Method::POST,
                &format!("/api/v1/datasets/{}", escape_component(pool)),
            )
            .json(&serde_json::json!({ "name": name, "options": options, "key": key })),
        )
        .await
    }

    /// Create a passphrase-keyed encrypted dataset. The passphrase travels
    /// once in the authenticated JSON body; it is never persisted or put in a
    /// URL/header, and the agent feeds it to `zfs create` on stdin.
    pub async fn create_dataset_with_passphrase(
        &self,
        pool: &str,
        name: &str,
        options: &std::collections::HashMap<String, String>,
        passphrase: &str,
    ) -> Result<(), AgentError> {
        self.do_empty(
            self.mutation_request(
                reqwest::Method::POST,
                &format!("/api/v1/datasets/{}", escape_component(pool)),
            )
            .json(
                &serde_json::json!({ "name": name, "options": options, "passphrase": passphrase }),
            ),
        )
        .await
    }

    pub async fn encryption_status(&self, dataset: &str) -> Result<EncryptionStatus, AgentError> {
        self.do_json(self.request(
            reqwest::Method::GET,
            &format!("/api/v1/encryption/status/{}", escape_dataset_path(dataset)),
        ))
        .await
    }

    pub async fn unlock_dataset(&self, dataset: &str, key: &[u8]) -> Result<(), AgentError> {
        self.do_empty(
            self.request(reqwest::Method::POST, "/api/v1/encryption/unlock")
                .json(&serde_json::json!({ "dataset": dataset, "key": key })),
        )
        .await
    }

    /// Unlock a passphrase-keyed dataset. The passphrase travels once in the
    /// authenticated body and is fed to `zfs load-key` on stdin.
    pub async fn unlock_dataset_with_passphrase(
        &self,
        dataset: &str,
        passphrase: &str,
    ) -> Result<(), AgentError> {
        self.do_empty(
            self.request(reqwest::Method::POST, "/api/v1/encryption/unlock")
                .json(&serde_json::json!({ "dataset": dataset, "passphrase": passphrase })),
        )
        .await
    }

    pub async fn lock_dataset(&self, dataset: &str) -> Result<(), AgentError> {
        self.do_empty(
            self.request(reqwest::Method::POST, "/api/v1/encryption/lock")
                .json(&serde_json::json!({ "dataset": dataset })),
        )
        .await
    }

    /// Rotate an encryption root's key to a new raw key (sent in the body).
    pub async fn change_dataset_key_raw(
        &self,
        dataset: &str,
        key: &[u8],
    ) -> Result<EncryptionStatus, AgentError> {
        // A rotation is a host mutation that can outlast the normal request
        // deadline; a late 180 s timeout must not look like a failed (and thus
        // revertible) rotation, so use the no-total-deadline mutation client.
        self.do_json(
            self.mutation_request(reqwest::Method::POST, "/api/v1/encryption/change-key")
                .json(&serde_json::json!({ "dataset": dataset, "keyformat": "raw", "key": key })),
        )
        .await
    }

    /// Rotate an encryption root's key to a new passphrase, which the agent
    /// feeds to `zfs change-key` on stdin and never stores.
    pub async fn change_dataset_key_passphrase(
        &self,
        dataset: &str,
        passphrase: &str,
    ) -> Result<EncryptionStatus, AgentError> {
        self.do_json(
            self.mutation_request(reqwest::Method::POST, "/api/v1/encryption/change-key")
                .json(&serde_json::json!({
                    "dataset": dataset, "keyformat": "passphrase", "passphrase": passphrase
                })),
        )
        .await
    }

    pub async fn destroy_dataset(&self, name: &str, recursive: bool) -> Result<(), AgentError> {
        // VM delete calls this path directly; the handler-owned destroy does
        // its own locking and calls `destroy_dataset_with_guid` instead.
        let _guard = crate::server::zfs::lock_dataset(name).await;
        self.destroy_dataset_with_guid(name, recursive, None).await
    }

    /// Destroy a dataset, binding the operation to the GUID the API listed.
    pub async fn destroy_dataset_with_guid(
        &self,
        name: &str,
        recursive: bool,
        guid: Option<&str>,
    ) -> Result<(), AgentError> {
        let mut query = Vec::new();
        if recursive {
            query.push("recursive=true".to_string());
        }
        if let Some(guid) = guid.filter(|g| !g.is_empty()) {
            query.push(format!("guid={}", query_escape(guid)));
        }
        let mut path = format!("/api/v1/datasets/{}", escape_dataset_path(name));
        if !query.is_empty() {
            path.push('?');
            path.push_str(&query.join("&"));
        }
        self.do_empty(self.mutation_request(reqwest::Method::DELETE, &path))
            .await
    }

    // ---- Per-user / per-group quotas (FR-QUO) ---------------------------

    /// Usage and quotas for both POSIX spaces of one dataset.
    pub async fn list_quotas(&self, dataset: &str) -> Result<DatasetQuotas, AgentError> {
        self.do_json(self.request(
            reqwest::Method::GET,
            &format!("/api/v1/quotas/{}", escape_dataset_path(dataset)),
        ))
        .await
    }

    /// Set a numeric quota (`bytes` must be > 0).
    pub async fn set_quota(
        &self,
        dataset: &str,
        kind: &str,
        id: u32,
        bytes: u64,
    ) -> Result<(), AgentError> {
        self.do_empty(
            self.mutation_request(
                reqwest::Method::PUT,
                &format!("/api/v1/quotas/{}", escape_dataset_path(dataset)),
            )
            .json(&serde_json::json!({ "kind": kind, "id": id, "bytes": bytes })),
        )
        .await
    }

    /// Clear a numeric quota.
    pub async fn clear_quota(&self, dataset: &str, kind: &str, id: u32) -> Result<(), AgentError> {
        self.do_empty(self.mutation_request(
            reqwest::Method::DELETE,
            &format!(
                "/api/v1/quotas/{}?kind={}&id={id}",
                escape_dataset_path(dataset),
                query_escape(kind)
            ),
        ))
        .await
    }

    // ---- zvols ----------------------------------------------------------

    pub async fn list_zvols(&self) -> Result<Vec<Zvol>, AgentError> {
        self.do_json(self.request(reqwest::Method::GET, "/api/v1/zvols"))
            .await
    }

    pub async fn list_pool_zvols(&self, pool: &str) -> Result<Vec<Zvol>, AgentError> {
        self.do_json(self.request(
            reqwest::Method::GET,
            &format!("/api/v1/zvols?pool={}", query_escape(pool)),
        ))
        .await
    }

    pub async fn create_zvol(
        &self,
        name: &str,
        size: &str,
        options: &std::collections::HashMap<String, String>,
    ) -> Result<(), AgentError> {
        self.do_empty(
            self.mutation_request(reqwest::Method::POST, "/api/v1/zvols")
                .json(&serde_json::json!({
                    "name": name, "size": size, "options": options
                })),
        )
        .await
    }

    pub async fn resize_zvol(&self, name: &str, size: &str) -> Result<(), AgentError> {
        self.do_empty(
            self.mutation_request(
                reqwest::Method::PUT,
                &format!("/api/v1/zvols?name={}", query_escape(name)),
            )
            .json(&serde_json::json!({ "size": size })),
        )
        .await
    }

    /// `confirm` must repeat the full zvol name; the agent also enforces it.
    pub async fn delete_zvol(&self, name: &str, confirm: &str) -> Result<(), AgentError> {
        let path = format!(
            "/api/v1/zvols?name={}&confirm={}",
            query_escape(name),
            query_escape(confirm)
        );
        self.do_empty(self.mutation_request(reqwest::Method::DELETE, &path))
            .await
    }

    // ---- Shares ---------------------------------------------------------

    pub async fn apply_shares_config(
        &self,
        req: &SharesConfigRequest,
    ) -> Result<SharesConfigStatus, AgentError> {
        self.do_json(
            self.request(reqwest::Method::PUT, "/api/v1/shares/config")
                .json(req),
        )
        .await
    }

    pub async fn get_shares_status(&self) -> Result<SharesConfigStatus, AgentError> {
        self.do_json(self.request(reqwest::Method::GET, "/api/v1/shares/status"))
            .await
    }

    pub async fn list_share_folders(&self, path: &str) -> Result<Vec<String>, AgentError> {
        let payload: FoldersPayload = self
            .do_json(self.request(
                reqwest::Method::GET,
                &format!("/api/v1/shares/folders?path={}", query_escape(path)),
            ))
            .await?;
        Ok(payload.folders)
    }

    pub async fn create_share_folder(&self, path: &str, name: &str) -> Result<String, AgentError> {
        let payload: std::collections::HashMap<String, String> = self
            .do_json(
                self.request(reqwest::Method::POST, "/api/v1/shares/folders")
                    .json(&serde_json::json!({ "path": path, "name": name })),
            )
            .await?;
        Ok(payload.get("path").cloned().unwrap_or_default())
    }

    pub async fn delete_share_folder(&self, path: &str) -> Result<(), AgentError> {
        self.do_empty(self.request(
            reqwest::Method::DELETE,
            &format!("/api/v1/shares/folders?path={}", query_escape(path)),
        ))
        .await
    }

    /// Give a newly created dataset root the share service ownership and mode
    /// (`10001:10000`, `02770`, or inherited ownership when the agent cannot
    /// chown). Runs before the first ACL preset is applied to the folder.
    pub async fn provision_dataset_root(&self, path: &str) -> Result<(), AgentError> {
        self.do_empty(
            self.mutation_request(reqwest::Method::POST, "/api/v1/shares/dataset-owner")
                .json(&serde_json::json!({ "path": path })),
        )
        .await
    }

    /// Read the live POSIX ACL of one share path (FR-ACL-03).
    pub async fn get_share_acl(&self, path: &str) -> Result<AgentAclView, AgentError> {
        self.do_json(self.request(
            reqwest::Method::GET,
            &format!("/api/v1/shares/acl?path={}", query_escape(path)),
        ))
        .await
    }

    /// Apply a validated ACL entry set to one share path (FR-ACL-03/04).
    ///
    /// This is a host mutation: it uses the no-total-deadline client so a
    /// recursive apply on a large tree is never cut off mid-write (R-045).
    pub async fn set_share_acl(
        &self,
        path: &str,
        entries: &[AgentAclEntry],
        default_entries: Option<&[AgentAclEntry]>,
        recursive: bool,
    ) -> Result<AgentAclView, AgentError> {
        let mut payload = serde_json::json!({
            "path": path,
            "entries": entries,
            "recursive": recursive,
        });
        if let Some(default) = default_entries {
            payload["default"] = serde_json::to_value(default).unwrap_or_default();
        }
        self.do_json(
            self.mutation_request(reqwest::Method::PUT, "/api/v1/shares/acl")
                .json(&payload),
        )
        .await
    }

    /// Read a dataset's ACL type and the descendants a recursive migration
    /// would touch (FR-ACL-08). Read-only.
    pub async fn get_share_acltype(&self, path: &str) -> Result<AgentAclTypeView, AgentError> {
        self.do_json(self.request(
            reqwest::Method::GET,
            &format!("/api/v1/shares/acltype?path={}", query_escape(path)),
        ))
        .await
    }

    /// Explicitly change a dataset's `acltype` (FR-ACL-08).
    ///
    /// This is a host mutation and may be recursive, so it uses the
    /// no-total-deadline client like the ACL write.
    pub async fn migrate_share_acltype(
        &self,
        path: &str,
        target: &str,
        recursive: bool,
        snapshot: &str,
    ) -> Result<AclTypeMigration, AgentError> {
        let payload = serde_json::json!({
            "path": path,
            "target": target,
            "recursive": recursive,
            "snapshot": snapshot,
        });
        self.do_json(
            self.mutation_request(reqwest::Method::PUT, "/api/v1/shares/acltype")
                .json(&payload),
        )
        .await
    }
}

/// One typed ACL entry as the agent exchanges it (`user`/`group`/`mask`/`other`
/// plus an optional numeric id and the three permission bits).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AgentAclEntry {
    pub tag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u32>,
    #[serde(default)]
    pub read: bool,
    #[serde(default)]
    pub write: bool,
    #[serde(default)]
    pub execute: bool,
}

/// The agent's live ACL view for one path.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AgentAclView {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub group: String,
    #[serde(default)]
    pub mode: String,
    #[serde(default, rename = "isDirectory")]
    pub is_directory: bool,
    #[serde(default)]
    pub access: Vec<AgentAclEntry>,
    #[serde(default, rename = "default")]
    pub default_entries: Option<Vec<AgentAclEntry>>,
    #[serde(default)]
    pub acltype: String,
    #[serde(default)]
    pub xattr: String,
    #[serde(default, rename = "aclSupported")]
    pub acl_supported: bool,
    #[serde(default, rename = "aclSupportError")]
    pub acl_support_error: String,
}

/// A dataset's ACL type and the scope a migration would touch (FR-ACL-08).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AgentAclTypeView {
    #[serde(default)]
    pub dataset: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub acltype: String,
    #[serde(default)]
    pub xattr: String,
    #[serde(default)]
    pub descendants: Vec<String>,
    #[serde(default, rename = "supportedTargets")]
    pub supported_targets: Vec<String>,
}

/// The outcome of an explicit ACL-type migration (FR-ACL-08).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AclTypeMigration {
    #[serde(default)]
    pub dataset: String,
    #[serde(default)]
    pub path: String,
    #[serde(default, rename = "previousAcltype")]
    pub previous_acltype: String,
    #[serde(default)]
    pub acltype: String,
    #[serde(default)]
    pub recursive: bool,
    /// The descendants captured by a recursive snapshot and re-typed.
    #[serde(default)]
    pub descendants: Vec<String>,
    #[serde(default)]
    pub snapshot: String,
    #[serde(default)]
    pub rollback: String,
}

#[derive(Deserialize)]
struct FoldersPayload {
    #[serde(default)]
    folders: Vec<String>,
}

/// Percent-escape one path component.
pub fn escape_component(s: &str) -> String {
    urlencode(s, false)
}

/// Escape each dataset component but keep the `/` separators.
pub fn escape_dataset_path(name: &str) -> String {
    name.split('/')
        .map(|p| urlencode(p, false))
        .collect::<Vec<_>>()
        .join("/")
}

fn query_escape(s: &str) -> String {
    urlencode(s, true)
}

/// Minimal RFC 3986 percent-encoding (no extra crate): unreserved chars pass,
/// everything else is `%XX`. In query mode a space becomes `+`.
fn urlencode(s: &str, query: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(b as char);
        } else if query && b == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_dataset_components() {
        assert_eq!(escape_dataset_path("tank/media 2026"), "tank/media%202026");
        assert_eq!(escape_component("a/b"), "a%2Fb");
        assert_eq!(query_escape("tank/media 2026"), "tank%2Fmedia+2026");
    }

    #[test]
    fn https_without_a_ca_is_refused() {
        let err = match Client::new("https://naslos-agent.naslos.svc:9090", "t", "") {
            Ok(_) => panic!("an https URL without a CA must be refused"),
            Err(e) => e,
        };
        assert!(err.contains("AGENT_CA_FILE"), "{err}");
        assert!(Client::new("http://127.0.0.1:9090", "t", "").is_ok());
    }

    #[test]
    fn base_url_uses_namespace() {
        // The pattern substitutes the namespace.
        let url = DEFAULT_BASE_URL_PATTERN.replace("{}", "naslos");
        assert_eq!(url, "https://naslos-agent.naslos.svc.cluster.local:9090");
    }

    /// A real agent dataset payload uses camelCase wire names
    /// (`usedBytes`, `referencedBytes`, `quotaBytes`, `refquotaBytes`). A
    /// missing rename leaves `used_bytes` at 0 and makes the quota alerting
    /// inert, so decode an actual sample and assert every field.
    #[test]
    fn a_real_agent_dataset_payload_decodes() {
        let payload = r#"{
            "name": "tank/media",
            "used": "1.5G",
            "avail": "9.0G",
            "refer": "512M",
            "mountpoint": "/var/mnt/tank/media",
            "usedBytes": 1610612736,
            "referencedBytes": 536870912,
            "mounted": true,
            "encryption": "-",
            "keystatus": "none",
            "encryptionRoot": "",
            "keyFormat": "",
            "guid": "12345678901234567890",
            "acltype": "posix",
            "quotaBytes": 2147483648,
            "refquotaBytes": 1073741824
        }"#;
        let ds: Dataset = serde_json::from_str(payload).expect("the agent payload must decode");
        assert_eq!(ds.name, "tank/media");
        assert_eq!(
            ds.used_bytes, 1_610_612_736,
            "usedBytes must map to used_bytes"
        );
        assert_eq!(
            ds.referenced_bytes, 536_870_912,
            "referencedBytes must map to referenced_bytes"
        );
        assert_eq!(ds.quota_bytes, Some(2_147_483_648));
        assert_eq!(ds.refquota_bytes, Some(1_073_741_824));
        assert!(ds.mounted);
    }

    /// A pool whose member list could not be read carries `disks:null`; that
    /// must not fail the whole `/api/volumes/zfs` response (it did on a pool
    /// imported by partuuid, whose `zpool status` shows GUIDs).
    #[test]
    fn null_pool_disks_decode_as_empty() {
        let pool: Pool = serde_json::from_str(
            r#"{"name":"Data","size":"10.9T","alloc":"6.08T","free":"4.83T","health":"ONLINE","topology":"","disks":null,"mountpoint":""}"#,
        )
        .expect("null disks must decode");
        assert!(pool.disks.is_empty());

        let importable: ImportablePool =
            serde_json::from_str(r#"{"name":"Data","state":"ONLINE","topology":"","disks":null}"#)
                .expect("null importable disks must decode");
        assert!(importable.disks.is_empty());
    }

    // ---- Streaming deadlines (W1) --------------------------------------
    //
    // Regression: both streaming methods used the ordinary client, whose
    // `.timeout()` is a **total** deadline including the body. Any `zfs send`
    // or `receive` longer than 180 s was therefore cut mid-transfer.

    use axum::body::Body;
    use axum::routing::get;
    use axum::Router;
    use futures::StreamExt;
    use std::time::Duration;
    use tokio::net::TcpListener;

    /// A mock agent whose send body emits `chunks` one-byte chunks `gap_ms`
    /// apart, stalling for five seconds after chunk `stall_after`.
    async fn spawn_stream_agent(chunks: usize, gap_ms: u64, stall_after: usize) -> String {
        let app = Router::new()
            .route(
                "/api/v1/zfs/send/{*dataset}",
                get(move || async move {
                    let body = futures::stream::unfold(0usize, move |i| async move {
                        if i >= chunks {
                            return None;
                        }
                        if i == stall_after {
                            tokio::time::sleep(Duration::from_secs(5)).await;
                        } else {
                            tokio::time::sleep(Duration::from_millis(gap_ms)).await;
                        }
                        Some((
                            Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"x")),
                            i + 1,
                        ))
                    });
                    Body::from_stream(body)
                }),
            )
            .route(
                "/api/v1/system/disk",
                get(|| async {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    axum::Json(serde_json::json!({ "total": 1 }))
                }),
            )
            .route(
                "/api/v1/encryption/change-key",
                axum::routing::post(|| async {
                    // Slower than the 100 ms total deadline in the test below.
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    axum::Json(serde_json::json!({
                        "name": "tank/media", "keystatus": "available",
                        "keyFormat": "raw"
                    }))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    fn send_opts() -> SendStreamOptions {
        SendStreamOptions {
            dataset: "tank/data".into(),
            to: "snap".into(),
            from: String::new(),
            raw: false,
            recursive: false,
        }
    }

    /// A mock agent that answers the receive route with `body`.
    async fn spawn_receive_agent(body: serde_json::Value) -> String {
        let app = Router::new().route(
            "/api/v1/zfs/receive/{*dataset}",
            axum::routing::post(move |req: axum::extract::Request| {
                let body = body.clone();
                async move {
                    let _ = axum::body::to_bytes(req.into_body(), usize::MAX).await;
                    axum::Json(body)
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn receive_surfaces_the_mountpoint_and_warnings() {
        let base = spawn_receive_agent(serde_json::json!({
            "status": "received",
            "dataset": "tank/data",
            "bytes": 4096,
            "mountpoint": "/var/mnt/tank/data",
            "warnings": ["received tank/data/child but left it unmounted"]
        }))
        .await;
        let client = Client::new(&base, "token", "").unwrap();
        let outcome = client
            .receive_stream_body_outcome("tank/data", false, tokio::io::empty())
            .await
            .expect("a warning without a mount failure is not an error");
        assert_eq!(outcome.mountpoint, "/var/mnt/tank/data");
        assert_eq!(outcome.bytes, 4096);
        assert_eq!(outcome.warnings.len(), 1);
    }

    #[tokio::test]
    async fn a_receive_that_could_not_mount_fails_the_job() {
        let base = spawn_receive_agent(serde_json::json!({
            "status": "received",
            "dataset": "tank/data",
            "bytes": 4096,
            "mountpoint": "",
            "warnings": ["received tank/data but could not mount it at /var/mnt/tank/data: permission denied"]
        }))
        .await;
        let client = Client::new(&base, "token", "").unwrap();
        let err = client
            .receive_stream_body("tank/data", false, tokio::io::empty())
            .await
            .expect_err("an unmounted receive must fail");
        assert!(err.message.contains("not mounted"), "{}", err.message);
        assert!(err.message.contains("could not mount"), "{}", err.message);
    }

    #[tokio::test]
    async fn an_old_agent_body_without_mount_details_is_accepted() {
        let base = spawn_receive_agent(serde_json::json!({ "status": "received" })).await;
        let client = Client::new(&base, "token", "").unwrap();
        let outcome = client
            .receive_stream_body_outcome("tank/data", false, tokio::io::empty())
            .await
            .expect("no report must not fail the receive");
        assert!(outcome.mountpoint.is_empty());
        assert!(outcome.warnings.is_empty());
    }

    /// The stream client ignores the total deadline: with a 50 ms total (the
    /// old behaviour would abort here) a 500 ms body still completes.
    #[tokio::test]
    async fn send_stream_is_not_bounded_by_the_total_timeout() {
        let base = spawn_stream_agent(5, 100, usize::MAX).await;
        let client = Client::with_timeouts(
            &base,
            "token",
            "",
            Duration::from_millis(50),
            Duration::from_secs(2),
        )
        .unwrap();

        let stream = client.send_stream(&send_opts()).await.unwrap();
        let mut chunks = 0usize;
        let mut stream = stream;
        while let Some(item) = stream.next().await {
            item.expect("no chunk error");
            chunks += 1;
        }
        assert_eq!(chunks, 5, "the whole body must arrive");
    }

    /// A stalled body still fails: the idle deadline is a real guard.
    #[tokio::test]
    async fn send_stream_fails_when_the_body_stalls() {
        let base = spawn_stream_agent(5, 10, 1).await;
        let client = Client::with_timeouts(
            &base,
            "token",
            "",
            Duration::from_secs(30),
            Duration::from_millis(100),
        )
        .unwrap();

        let stream = client.send_stream(&send_opts()).await.unwrap();
        let outcome = tokio::time::timeout(Duration::from_millis(900), async move {
            let mut stream = stream;
            let mut chunks = 0usize;
            while let Some(item) = stream.next().await {
                if item.is_err() {
                    return Err(());
                }
                chunks += 1;
            }
            Ok(chunks)
        })
        .await
        .expect("the idle deadline must fire, not hang");

        assert!(outcome.is_err(), "a stalled stream must surface an error");
    }

    /// Ordinary calls keep the total deadline.
    #[tokio::test]
    async fn json_calls_still_use_the_total_timeout() {
        let base = spawn_stream_agent(0, 0, usize::MAX).await;
        let client = Client::with_timeouts(
            &base,
            "token",
            "",
            Duration::from_millis(100),
            Duration::from_secs(5),
        )
        .unwrap();

        let started = std::time::Instant::now();
        let err = client.get_disk_usage().await.expect_err("must time out");
        assert_eq!(err.status, 0, "transport-level failure");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the 100 ms total deadline did not fire: {:?}",
            started.elapsed()
        );
    }

    /// A key rotation is a host mutation: it must run on the mutation client
    /// (no total deadline), so a slow `zfs change-key` is not cut off and then
    /// mistaken for a revertible failure.
    #[tokio::test]
    async fn change_key_is_not_bounded_by_the_total_timeout() {
        let base = spawn_stream_agent(0, 0, usize::MAX).await;
        let client = Client::with_timeouts(
            &base,
            "token",
            "",
            Duration::from_millis(100),
            Duration::from_secs(5),
        )
        .unwrap();

        // The endpoint sleeps 400 ms; a total-deadline request would fail.
        let status = client
            .change_dataset_key_raw("tank/media", &[1u8; 32])
            .await
            .expect("the rotation must outlive the total deadline");
        assert_eq!(status.key_format, "raw");
    }
}

// ---- Streaming (buddy send/restore) -------------------------------------

/// A snapshot's identity, from the agent's `/zfs/snapshots`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SnapshotInfo {
    /// Dataset that owns the snapshot. The recursive listing flattens paths,
    /// so this is what lets a caller tell a root snapshot from a child one.
    #[serde(default)]
    pub dataset: String,
    pub name: String,
    #[serde(default)]
    pub guid: String,
    #[serde(default)]
    pub created: String,
}

/// A snapshot with its owning storage schedule, from the agent's
/// `/api/v1/snapshot-properties/{dataset}` route. `schedule` is empty for a
/// user snapshot or a legacy scheduled snapshot created before ownership was
/// recorded as a property.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotSchedule {
    pub path: String,
    #[serde(default)]
    pub schedule: String,
}

/// A snapshot with exact sizes, holds, clone and schedule ownership, from the
/// agent's `/api/v1/snapshot-details/{dataset}` route (FR-STO-18/19).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotDetail {
    pub name: String,
    pub path: String,
    #[serde(default)]
    pub creation: i64,
    #[serde(default, rename = "usedBytes")]
    pub used_bytes: i64,
    #[serde(default, rename = "referencedBytes")]
    pub referenced_bytes: i64,
    #[serde(default)]
    pub holds: Vec<String>,
    #[serde(default)]
    pub schedule: String,
    #[serde(default, rename = "scheduleOwned")]
    pub schedule_owned: bool,
    #[serde(default)]
    pub clones: Vec<String>,
}

/// Header carrying a raw dataset key for a raw (encrypted) receive. The agent
/// reads it only on the authenticated, cluster-internal channel; the key never
/// enters a URL, argv or log line.
pub const RECEIVE_UNLOCK_HEADER: &str = "x-naslos-unlock-key";

/// Lowercase hex for the receive-key header (the agent decodes 32 bytes).
fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Options for a `zfs send`.
#[derive(Debug, Clone, Default)]
pub struct SendStreamOptions {
    pub dataset: String,
    pub to: String,
    pub from: String,
    pub raw: bool,
    /// Send descendant datasets too (`zfs send -r`, no property propagation).
    pub recursive: bool,
}

fn send_path(opts: &SendStreamOptions) -> String {
    let mut path = format!(
        "/api/v1/zfs/send/{}?to={}",
        escape_dataset_path(&opts.dataset),
        urlencode(&opts.to, true)
    );
    if !opts.from.is_empty() {
        path.push_str(&format!("&from={}", urlencode(&opts.from, true)));
    }
    path.push_str(if opts.raw { "&raw=true" } else { "&raw=false" });
    if opts.recursive {
        path.push_str("&recursive=true");
    }
    path
}

impl Client {
    /// Open a `zfs send` stream as an async reader.
    pub async fn send_stream(
        &self,
        opts: &SendStreamOptions,
    ) -> Result<futures::stream::BoxStream<'static, Result<bytes::Bytes, std::io::Error>>, AgentError>
    {
        let resp = self
            .stream_request(reqwest::Method::GET, &send_path(opts))
            .send()
            .await
            .map_err(|e| AgentError {
                status: 0,
                message: format!("starting zfs send: {e}"),
            })?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            let body = resp.bytes().await.unwrap_or_default();
            return Err(AgentError {
                status,
                message: String::from_utf8_lossy(&body).trim().to_string(),
            });
        }
        use futures::StreamExt;
        Ok(resp
            .bytes_stream()
            .map(|r| r.map_err(std::io::Error::other))
            .boxed())
    }

    /// Ask the agent to estimate the stream size (`zfs send -nP`).
    pub async fn estimate_send(&self, opts: &SendStreamOptions) -> Result<i64, AgentError> {
        let path = format!("{}&estimate=true", send_path(opts));
        let payload: serde_json::Value = self
            .do_json(self.request(reqwest::Method::GET, &path))
            .await?;
        Ok(payload.get("bytes").and_then(|v| v.as_i64()).unwrap_or(0))
    }

    /// A dataset's snapshots with GUIDs, including child datasets.
    pub async fn snapshots_with_guid(
        &self,
        dataset: &str,
    ) -> Result<Vec<SnapshotInfo>, AgentError> {
        let path = format!("/api/v1/zfs/snapshots/{}", escape_dataset_path(dataset));
        let list: Vec<SnapshotInfo> = self
            .do_json(self.request(reqwest::Method::GET, &path))
            .await?;
        Ok(list)
    }

    /// A dataset's own snapshots with GUIDs, excluding child datasets. Local
    /// replication compares exactly the source and destination roots.
    pub async fn snapshots_with_guid_shallow(
        &self,
        dataset: &str,
    ) -> Result<Vec<SnapshotInfo>, AgentError> {
        let path = format!(
            "/api/v1/zfs/snapshots/{}?recursive=false",
            escape_dataset_path(dataset)
        );
        let list: Vec<SnapshotInfo> = self
            .do_json(self.request(reqwest::Method::GET, &path))
            .await?;
        Ok(list)
    }

    /// Create a snapshot on the host.
    pub async fn create_snapshot(&self, dataset: &str, name: &str) -> Result<(), AgentError> {
        self.create_snapshot_with(dataset, name, false).await
    }

    /// Create a snapshot, optionally recursing into child datasets.
    pub async fn create_snapshot_with(
        &self,
        dataset: &str,
        name: &str,
        recursive: bool,
    ) -> Result<(), AgentError> {
        let path = format!("/api/v1/snapshots/{}", escape_dataset_path(dataset));
        self.do_empty(
            self.request(reqwest::Method::POST, &path)
                .json(&serde_json::json!({ "name": name, "recursive": recursive })),
        )
        .await
    }

    /// Create a scheduled snapshot and record its owning schedule atomically
    /// in the same `zfs snapshot -o user:naslos:schedule=...` call. The agent
    /// takes the dataset mutation lock, so a rollback cannot destroy a snapshot
    /// created between its pre-check and `zfs rollback` (FR-STO-10/19).
    pub async fn create_snapshot_with_schedule(
        &self,
        dataset: &str,
        name: &str,
        recursive: bool,
        schedule: &str,
    ) -> Result<(), AgentError> {
        let path = format!("/api/v1/snapshots/{}", escape_dataset_path(dataset));
        self.do_empty(
            self.request(reqwest::Method::POST, &path)
                .json(&serde_json::json!({
                    "name": name,
                    "recursive": recursive,
                    "schedule": schedule
                })),
        )
        .await?;
        // An older agent ignores the unknown `schedule` field and creates an
        // untagged snapshot (serde default). Verify the ownership property and
        // fall back to the old two-step write. Destructive cleanup runs only
        // when a successful read proves a snapshot has no schedule property
        // (FR-STO-10/19): a transient read error must never delete a valid
        // recovery point.
        let exact_path = format!("{dataset}@{name}");
        let snapshot_name = name.to_string();
        // A non-recursive run owns exactly `dataset@name`. A recursive run owns
        // every descendant with this snapshot name. Never match a sibling's
        // snapshot that happens to share the same second-derived name.
        let in_run = |path: &str| {
            if recursive {
                path.rsplit_once('@')
                    .map(|(_, snap)| snap == snapshot_name.as_str())
                    .unwrap_or(false)
            } else {
                path == exact_path
            }
        };
        let created = |entries: &[SnapshotSchedule]| {
            entries
                .iter()
                .filter(|entry| in_run(&entry.path))
                .cloned()
                .collect::<Vec<_>>()
        };
        let all_owned = |entries: &[SnapshotSchedule]| {
            let owned = created(entries);
            !owned.is_empty() && owned.iter().all(|entry| entry.schedule == schedule)
        };

        let entries = match self.snapshot_schedules(dataset).await {
            Ok(entries) => entries,
            Err(e) => {
                return Err(AgentError {
                    status: 409,
                    message: format!(
                        "agent created {dataset}@{name} but ownership cannot be verified: {e}; the snapshot was left in place"
                    ),
                });
            }
        };
        if all_owned(&entries) {
            return Ok(());
        }

        if let Err(e) = self
            .set_snapshot_schedule(dataset, name, schedule, recursive)
            .await
        {
            let cleanup = self
                .cleanup_proven_untagged(dataset, name, schedule, recursive)
                .await;
            return Err(AgentError {
                status: 409,
                message: format!(
                    "agent created {dataset}@{name} but the fallback property write failed: {e}; {cleanup}"
                ),
            });
        }
        let entries = match self.snapshot_schedules(dataset).await {
            Ok(entries) => entries,
            Err(e) => {
                return Err(AgentError {
                    status: 409,
                    message: format!(
                        "agent tagged {dataset}@{name} but ownership cannot be verified: {e}; snapshots were left in place"
                    ),
                });
            }
        };
        let owned = created(&entries);
        if owned.is_empty() {
            let cleanup = self
                .cleanup_proven_untagged(dataset, name, schedule, recursive)
                .await;
            return Err(AgentError {
                status: 409,
                message: format!(
                    "agent created {dataset}@{name} but the ownership property is missing; {cleanup}"
                ),
            });
        }
        if owned.iter().all(|entry| entry.schedule == schedule) {
            return Ok(());
        }
        let cleanup = self
            .cleanup_proven_untagged(dataset, name, schedule, recursive)
            .await;
        Err(AgentError {
            status: 409,
            message: format!(
                "agent tagged only part of the recursive run for {dataset}@{name}; {cleanup}"
            ),
        })
    }

    /// Best-effort removal of the just-created snapshots that a **successful**
    /// metadata read proves have no owner (`user:naslos:schedule` absent).
    /// Only paths whose snapshot name matches this run are touched; a failed
    /// read deletes nothing. Returns a human-readable cleanup outcome.
    async fn cleanup_proven_untagged(
        &self,
        dataset: &str,
        name: &str,
        schedule: &str,
        recursive: bool,
    ) -> String {
        let entries = match self.snapshot_schedules(dataset).await {
            Ok(entries) => entries,
            Err(e) => {
                return format!("ownership could not be re-read ({e}), so no snapshot was removed");
            }
        };
        let exact_path = format!("{dataset}@{name}");
        let untagged: Vec<String> = entries
            .iter()
            .filter(|entry| {
                if !entry.schedule.is_empty() {
                    return false;
                }
                if recursive {
                    entry
                        .path
                        .rsplit_once('@')
                        .map(|(_, snap)| snap == name)
                        .unwrap_or(false)
                } else {
                    entry.path == exact_path
                }
            })
            .map(|entry| entry.path.clone())
            .collect();
        if untagged.is_empty() {
            return format!(
                "no snapshot without owner {schedule:?} was found; nothing was removed"
            );
        }
        let mut removed = Vec::new();
        let mut failed = Vec::new();
        for path in untagged {
            let Some((owner, snap)) = path.rsplit_once('@') else {
                continue;
            };
            match self.destroy_snapshot(owner, snap).await {
                Ok(()) => removed.push(path),
                Err(e) => failed.push(format!("{path}: {e}")),
            }
        }
        let mut outcome = if removed.is_empty() {
            "no untagged snapshot could be removed".to_string()
        } else {
            format!("removed untagged snapshot(s): {}", removed.join(", "))
        };
        if !failed.is_empty() {
            outcome.push_str(&format!("; failed: {}", failed.join(", ")));
        }
        outcome
    }

    /// Every snapshot path under a dataset (`pool/ds@snap`), in creation order.
    pub async fn snapshot_paths(&self, dataset: &str) -> Result<Vec<String>, AgentError> {
        let path = format!(
            "/api/v1/snapshots/{}?paths=true",
            escape_dataset_path(dataset)
        );
        self.do_json(self.request(reqwest::Method::GET, &path))
            .await
    }

    /// Every snapshot under a dataset with its owning schedule property.
    pub async fn snapshot_schedules(
        &self,
        dataset: &str,
    ) -> Result<Vec<SnapshotSchedule>, AgentError> {
        let path = format!(
            "/api/v1/snapshot-properties/{}",
            escape_dataset_path(dataset)
        );
        self.do_json(self.request(reqwest::Method::GET, &path))
            .await
    }

    /// Record the owning schedule on a snapshot (and a recursive snapshot's
    /// descendants). The agent only writes `user:naslos:schedule`.
    pub async fn set_snapshot_schedule(
        &self,
        dataset: &str,
        name: &str,
        schedule: &str,
        recursive: bool,
    ) -> Result<(), AgentError> {
        let path = format!(
            "/api/v1/snapshot-properties/{}",
            escape_dataset_path(dataset)
        );
        self.do_empty(
            self.request(reqwest::Method::PUT, &path)
                .json(&serde_json::json!({
                    "name": name,
                    "schedule": schedule,
                    "recursive": recursive,
                })),
        )
        .await
    }

    /// Destroy one snapshot (`zfs destroy dataset@name`). The agent refuses a
    /// snapshot with holds or clones before running the command (FR-STO-20).
    pub async fn destroy_snapshot(&self, dataset: &str, name: &str) -> Result<(), AgentError> {
        let path = format!(
            "/api/v1/snapshots/{}?name={}",
            escape_dataset_path(dataset),
            query_escape(name)
        );
        self.do_empty(self.mutation_request(reqwest::Method::DELETE, &path))
            .await
    }

    /// Set the editable dataset properties (FR-STO-17).
    pub async fn update_dataset_properties(
        &self,
        dataset: &str,
        options: &std::collections::HashMap<String, String>,
    ) -> Result<(), AgentError> {
        let path = format!("/api/v1/datasets/{}", escape_dataset_path(dataset));
        self.do_empty(
            self.mutation_request(reqwest::Method::PUT, &path)
                .json(&serde_json::json!({ "options": options })),
        )
        .await
    }

    /// A dataset's own snapshots with exact sizes, holds, clones and schedule
    /// ownership (FR-STO-18/19).
    pub async fn snapshot_details(&self, dataset: &str) -> Result<Vec<SnapshotDetail>, AgentError> {
        let path = format!("/api/v1/snapshot-details/{}", escape_dataset_path(dataset));
        self.do_json(self.request(reqwest::Method::GET, &path))
            .await
    }

    /// Hold a snapshot (FR-STO-18).
    pub async fn hold_snapshot(
        &self,
        dataset: &str,
        name: &str,
        tag: &str,
    ) -> Result<(), AgentError> {
        self.do_empty(
            self.mutation_request(reqwest::Method::POST, "/api/v1/snapshot-holds")
                .json(&serde_json::json!({ "dataset": dataset, "name": name, "tag": tag })),
        )
        .await
    }

    /// Release a snapshot hold (FR-STO-18).
    pub async fn release_snapshot(
        &self,
        dataset: &str,
        name: &str,
        tag: &str,
    ) -> Result<(), AgentError> {
        let path = format!(
            "/api/v1/snapshot-holds?dataset={}&name={}&tag={}",
            query_escape(dataset),
            query_escape(name),
            query_escape(tag)
        );
        self.do_empty(self.mutation_request(reqwest::Method::DELETE, &path))
            .await
    }

    /// Clone a snapshot to a new dataset in the same pool (FR-STO-20).
    pub async fn clone_snapshot(
        &self,
        dataset: &str,
        name: &str,
        target: &str,
    ) -> Result<(), AgentError> {
        self.do_empty(
            self.mutation_request(reqwest::Method::POST, "/api/v1/snapshot-clone")
                .json(&serde_json::json!({ "dataset": dataset, "name": name, "target": target })),
        )
        .await
    }

    /// Promote a clone dataset (FR-STO-20).
    pub async fn promote_dataset(&self, dataset: &str) -> Result<(), AgentError> {
        self.do_empty(
            self.mutation_request(reqwest::Method::POST, "/api/v1/dataset-promote")
                .json(&serde_json::json!({ "dataset": dataset })),
        )
        .await
    }

    /// Start a scrub on a pool (`zpool scrub <pool>`).
    pub async fn scrub_pool(&self, pool: &str) -> Result<(), AgentError> {
        let path = format!("/api/v1/pools/{}/scrub", escape_component(pool));
        self.do_empty(self.request(reqwest::Method::POST, &path))
            .await
    }

    /// Roll a dataset back to one of its snapshots with the legacy
    /// `zfs rollback -r` behaviour (newer snapshots are deleted). The agent
    /// still refuses when a newer snapshot is schedule-owned, held or cloned.
    /// Used by the VM restore and Buddy recovery paths.
    pub async fn rollback_snapshot(&self, dataset: &str, name: &str) -> Result<(), AgentError> {
        // Recovery callers (VM restore, Buddy recovery) serialize the rollback
        // under the per-dataset API lock here.
        let _guard = crate::server::zfs::lock_dataset(dataset).await;
        self.rollback_snapshot_checked(dataset, name, true, true)
            .await
    }

    /// Roll a dataset back, choosing explicitly whether newer snapshots may be
    /// destroyed (FR-STO-19). The dataset lifecycle route passes the operator's
    /// `destroyNewer`; the agent refuses to destroy a schedule-owned, held or
    /// cloned newer snapshot in every case.
    ///
    /// Callers MUST hold the per-dataset API lock (`lock_dataset`) across this
    /// call. The dataset rollback handler takes it once around its mutable
    /// check, writer check, GUID capture/re-verification, quiesce and this
    /// call; acquiring it here too would deadlock on the non-reentrant mutex.
    pub async fn rollback_snapshot_checked(
        &self,
        dataset: &str,
        name: &str,
        destroy_newer: bool,
        acknowledge_writers: bool,
    ) -> Result<(), AgentError> {
        let path = format!("/api/v1/rollback/{}", escape_dataset_path(dataset));
        self.do_empty(self.mutation_request(reqwest::Method::POST, &path).json(
            &serde_json::json!({
                "name": name,
                "destroyNewer": destroy_newer,
                "acknowledgeWriters": acknowledge_writers
            }),
        ))
        .await
    }

    /// Stream a restore body into `zfs receive`. The reader is consumed as the
    /// request body; the call resolves when the agent finishes the receive.
    /// A receive that completed but could not mount the result is an error:
    /// the data would live in a shadow directory, invisible to shares/apps.
    pub async fn receive_stream_body(
        &self,
        dataset: &str,
        force: bool,
        reader: impl tokio::io::AsyncRead + Send + 'static,
    ) -> Result<(), AgentError> {
        self.receive_stream_body_outcome(dataset, force, reader)
            .await
            .map(|_| ())
    }

    /// Like [`receive_stream_body`](Self::receive_stream_body), returning the
    /// agent's report (mountpoint and warnings) so a job can surface where the
    /// replica was mounted and why a child may still be unmounted.
    pub async fn receive_stream_body_outcome(
        &self,
        dataset: &str,
        force: bool,
        reader: impl tokio::io::AsyncRead + Send + 'static,
    ) -> Result<ReceiveOutcome, AgentError> {
        self.receive_stream_body_outcome_raw(dataset, force, false, None, reader)
            .await
    }

    /// Receive one stream, optionally raw and with the raw key the agent loads
    /// before finalizing the mount (encrypted replication, FR-ENC-07). A raw
    /// receive is never forced: `zfs receive -F` cannot replace an encrypted
    /// dataset, and the API never mixes the two.
    pub async fn receive_stream_body_outcome_raw(
        &self,
        dataset: &str,
        force: bool,
        raw: bool,
        unlock_key: Option<&[u8]>,
        reader: impl tokio::io::AsyncRead + Send + 'static,
    ) -> Result<ReceiveOutcome, AgentError> {
        // Serialize receive against create/destroy/rollback for this name.
        // Both replication and Buddy restore call this one place.
        let _guard = crate::server::zfs::lock_dataset(dataset).await;
        // `force=true` is the API's explicit confirmation: the agent refuses
        // `-F` without a matching `confirm` query.
        let mut path = format!(
            "/api/v1/zfs/receive/{}?force={}&raw={}",
            escape_dataset_path(dataset),
            force,
            raw
        );
        if force {
            path.push_str(&format!("&confirm={}", query_escape(dataset)));
        }
        let stream = tokio_util::io::ReaderStream::new(reader);
        let body = reqwest::Body::wrap_stream(stream);
        let mut request = self
            .stream_request(reqwest::Method::POST, &path)
            .header("Content-Type", "application/octet-stream");
        if let Some(key) = unlock_key {
            request = request.header(RECEIVE_UNLOCK_HEADER, hex_encode(key));
        }
        let resp = request.body(body).send().await.map_err(|e| AgentError {
            status: 0,
            message: format!("zfs receive: {e}"),
        })?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            let body = resp.bytes().await.unwrap_or_default();
            return Err(AgentError {
                status,
                message: String::from_utf8_lossy(&body).trim().to_string(),
            });
        }
        let body = resp.bytes().await.unwrap_or_default();
        receive_outcome(&body, dataset)
    }
}

/// The agent's report for one `zfs receive`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReceiveOutcome {
    #[serde(default)]
    pub dataset: String,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub mountpoint: String,
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Parse the agent's 2xx receive body. Older agents answer with a body that
/// has no `mountpoint`/`warnings`; that is accepted as "no report" rather than
/// a failure. A body that reports an empty mountpoint, or a warning saying the
/// dataset could not be mounted, fails the receive: the replica would not be
/// visible at its mountpoint.
fn receive_outcome(body: &[u8], dataset: &str) -> Result<ReceiveOutcome, AgentError> {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return Ok(ReceiveOutcome {
            dataset: dataset.to_string(),
            ..ReceiveOutcome::default()
        });
    };
    let warnings: Vec<String> = value
        .get("warnings")
        .and_then(|w| w.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|w| w.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let mountpoint = value
        .get("mountpoint")
        .and_then(|m| m.as_str())
        .map(str::to_string);
    let mount_failed = mountpoint.as_deref().is_some_and(str::is_empty)
        || warnings.iter().any(|w| w.contains("could not mount"));
    if mount_failed {
        let detail = if warnings.is_empty() {
            "the agent reported no mountpoint".to_string()
        } else {
            warnings.join("; ")
        };
        return Err(AgentError {
            status: 200,
            message: format!(
                "zfs receive into {dataset} completed but the dataset is not mounted: {detail}"
            ),
        });
    }
    Ok(ReceiveOutcome {
        dataset: value
            .get("dataset")
            .and_then(|d| d.as_str())
            .unwrap_or(dataset)
            .to_string(),
        bytes: value.get("bytes").and_then(|b| b.as_u64()).unwrap_or(0),
        mountpoint: mountpoint.unwrap_or_default(),
        warnings,
    })
}

/// Host filesystem usage, reported by the agent (it can statvfs the host).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct DiskUsage {
    #[serde(default)]
    pub total: u64,
    #[serde(default)]
    pub free: u64,
    #[serde(default)]
    pub used: u64,
    #[serde(default, rename = "usagePercent")]
    pub usage_percent: f64,
}

impl Client {
    /// The host EPHEMERAL partition's usage.
    pub async fn get_disk_usage(&self) -> Result<DiskUsage, AgentError> {
        self.do_json(self.request(reqwest::Method::GET, "/api/v1/system/disk"))
            .await
    }

    /// Flush the host filesystems before a power-off (FR-UPS-04): the agent
    /// runs `chroot /host sync`. A NUT shutdown must never `zpool export`.
    pub async fn sync(&self) -> Result<(), AgentError> {
        self.do_empty(self.mutation_request(reqwest::Method::POST, "/api/v1/system/sync"))
            .await
    }
}
