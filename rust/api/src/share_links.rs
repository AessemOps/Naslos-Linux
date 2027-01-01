//! Share links (FR-LINK): download-only links to one file or folder.
//!
//! The store persists `share-links.json` (mode 0600) on the state volume with
//! the same corrupt-store policy as the other stores: a corrupt or unreadable
//! document fails closed, is copied aside and is never silently overwritten.
//! Tokens are 256 random bits; only their SHA-256 hash is stored, so a lost
//! URL can only be replaced by creating a new link. Optional passwords are
//! hashed with Argon2id.

use argon2::password_hash::{PasswordHash, SaltString};
use argon2::{Algorithm, Argon2, Params, PasswordHasher, PasswordVerifier, Version};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::apps::DnsState;

/// Share-link lifetime when the caller does not ask for one, in days.
pub const DEFAULT_EXPIRY_DAYS: u32 = 7;
/// Token entropy in bytes (256 bits).
pub const TOKEN_BYTES: usize = 32;
/// Lowercase hex token length.
pub const TOKEN_LEN: usize = TOKEN_BYTES * 2;
/// Minimum password length accepted for a new link.
pub const MIN_PASSWORD_LEN: usize = 4;
/// Maximum password length accepted for a new link.
pub const MAX_PASSWORD_LEN: usize = 256;
/// Longest link display name.
pub const MAX_NAME_LEN: usize = 128;
/// Longest dataset path stored on a link.
pub const MAX_PATH_LEN: usize = 4096;

/// Default per-IP request budget for the `/s/*` listener (per minute).
pub const PER_IP_PER_MINUTE: usize = 60;
/// Default per-link request budget (per minute).
pub const PER_LINK_PER_MINUTE: usize = 120;
/// Failed password attempts before a backoff starts.
pub const PASSWORD_MAX_FAILURES: u32 = 5;
/// Global concurrent download cap (FR-LINK-06).
pub const MAX_CONCURRENT_DOWNLOADS: usize = 4;
/// Maximum concurrent Argon2id hash/verify tasks. Each Argon2id call holds
/// roughly 19 MiB, so this cap keeps the API pod well below its memory limit.
pub const MAX_CONCURRENT_ARGON2: usize = 4;
/// Per-user request budget for password-protected link creation (per minute).
pub const PASSWORD_LINK_CREATE_PER_MINUTE: usize = 10;
/// Default file location on the state volume.
pub const DEFAULT_CONFIG: &str = "/var/lib/naslos/share-links.json";

/// A persisted share link. `token_hash` is lowercase hex SHA-256 of the token;
/// the plaintext token is never persisted. `password_hash` is an Argon2id PHC
/// string when a password was set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkRecord {
    pub id: String,
    pub name: String,
    /// Creator username (POSIX/owner identity used for every access).
    #[serde(default)]
    pub creator: String,
    /// Dataset GUID the link is bound to.
    pub dataset: String,
    /// Dataset name at creation (display/audit only; resolution re-checks GUID).
    #[serde(default)]
    pub dataset_name: String,
    /// Relative path inside the dataset (`""` for the dataset root).
    #[serde(default)]
    pub path: String,
    /// `file` or `folder`.
    pub kind: String,
    #[serde(default)]
    pub device: u64,
    pub inode: u64,
    pub token_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_hash: Option<String>,
    #[serde(rename = "createdAt")]
    pub created_at: String,
    #[serde(rename = "expiresAt")]
    pub expires_at: String,
    #[serde(default)]
    pub downloads: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_downloads: Option<u64>,
}

impl LinkRecord {
    /// Expired links fail closed, including an unparsable timestamp.
    pub fn is_expired(&self, now: chrono::DateTime<chrono::Utc>) -> bool {
        chrono::DateTime::parse_from_rfc3339(&self.expires_at)
            .map(|at| at.with_timezone(&chrono::Utc) <= now)
            .unwrap_or(true)
    }

    pub fn download_limit_reached(&self) -> bool {
        self.max_downloads
            .is_some_and(|limit| self.downloads >= limit)
    }

    pub fn has_password(&self) -> bool {
        self.password_hash
            .as_deref()
            .is_some_and(|hash| !hash.is_empty())
    }

    pub fn view(&self, include_owner: bool) -> LinkView {
        LinkView {
            id: self.id.clone(),
            name: self.name.clone(),
            dataset: self.dataset.clone(),
            path: self.path.clone(),
            kind: self.kind.clone(),
            created_at: self.created_at.clone(),
            expires_at: self.expires_at.clone(),
            downloads: self.downloads,
            max_downloads: self.max_downloads,
            has_password: self.has_password(),
            owner: include_owner.then(|| self.creator.clone()),
        }
    }
}

/// The public API shape of a link (never includes the token or its hash).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkView {
    pub id: String,
    pub name: String,
    pub dataset: String,
    pub path: String,
    pub kind: String,
    #[serde(rename = "createdAt")]
    pub created_at: String,
    #[serde(rename = "expiresAt")]
    pub expires_at: String,
    pub downloads: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_downloads: Option<u64>,
    #[serde(default, rename = "hasPassword")]
    pub has_password: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

/// Parameters for creating a link; validation of path/ownership happens in the
/// handler, which has the broker and the dataset lookup.
#[derive(Debug, Clone)]
pub struct NewLink {
    pub name: String,
    pub creator: String,
    pub dataset: String,
    pub dataset_name: String,
    pub path: String,
    pub kind: String,
    pub device: u64,
    pub inode: u64,
    pub password_hash: Option<String>,
    pub expires_in_days: u32,
    pub max_downloads: Option<u64>,
}

#[derive(Default, Serialize, Deserialize)]
struct Persisted {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    links: Vec<LinkRecord>,
    #[serde(default, rename = "publicDns", skip_serializing_if = "Option::is_none")]
    public_dns: Option<DnsState>,
    #[serde(default, rename = "publicRoutePending")]
    public_route_pending: bool,
}

struct Inner {
    links: Vec<LinkRecord>,
    public_dns: Option<DnsState>,
    public_route_pending: bool,
}

/// Result of trying to count a download against a link's limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadStart {
    Counted(u64),
    LimitReached,
    NotFound,
}

pub struct Store {
    path: String,
    inner: Mutex<Inner>,
    loaded: AtomicBool,
    load_error: Mutex<Option<String>>,
}

impl Store {
    pub fn new(path: &str) -> Self {
        let store = Self {
            path: path.to_string(),
            inner: Mutex::new(Inner {
                links: Vec::new(),
                public_dns: None,
                public_route_pending: false,
            }),
            loaded: AtomicBool::new(false),
            load_error: Mutex::new(None),
        };
        store.load();
        store
    }

    pub fn from_env() -> Self {
        Self::new(
            &std::env::var("SHARE_LINKS_CONFIG").unwrap_or_else(|_| DEFAULT_CONFIG.to_string()),
        )
    }

    /// In-memory store for tests and fixtures.
    pub fn for_test() -> Self {
        Self::new("")
    }

    fn load(&self) {
        self.loaded.store(false, Ordering::SeqCst);
        *self.load_error.lock().unwrap() = None;
        if self.path.is_empty() {
            self.loaded.store(true, Ordering::SeqCst);
            return;
        }
        let data = match std::fs::read(&self.path) {
            Ok(data) => data,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.loaded.store(true, Ordering::SeqCst);
                return;
            }
            Err(e) => {
                let message = format!(
                    "the share-link store {} could not be read: {e}; refusing to change share links",
                    self.path
                );
                tracing::error!("{message}");
                *self.load_error.lock().unwrap() = Some(message);
                return;
            }
        };
        if data.iter().all(|b| b.is_ascii_whitespace()) {
            self.loaded.store(true, Ordering::SeqCst);
            return;
        }
        match serde_json::from_slice::<Persisted>(&data) {
            Ok(p) => {
                let mut inner = self.inner.lock().unwrap();
                inner.links = p.links;
                inner.public_dns = p.public_dns;
                inner.public_route_pending = p.public_route_pending;
                self.loaded.store(true, Ordering::SeqCst);
            }
            Err(e) => {
                let backup = match crate::shares::backup_corrupt_store(&self.path, &data) {
                    Ok(path) => format!(" (backup saved to {})", path.display()),
                    Err(backup_err) => format!(" ({backup_err})"),
                };
                let message = format!(
                    "the share-link store {} is corrupt: {e}{backup}; repair it or replace it with a valid store before changing share links",
                    self.path
                );
                tracing::error!("{message}");
                *self.load_error.lock().unwrap() = Some(message);
            }
        }
    }

    pub fn loaded(&self) -> bool {
        self.loaded.load(Ordering::SeqCst)
    }

    pub fn load_error(&self) -> Option<String> {
        self.load_error.lock().unwrap().clone()
    }

    /// Fail closed unless the persisted document was read successfully.
    pub fn require_loaded(&self) -> Result<(), String> {
        match self.load_error.lock().unwrap().clone() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn save_locked(&self, inner: &Inner) -> Result<(), String> {
        if self.path.is_empty() {
            return Ok(());
        }
        let persisted = Persisted {
            version: 1,
            links: inner.links.clone(),
            public_dns: inner.public_dns.clone(),
            public_route_pending: inner.public_route_pending,
        };
        let data = serde_json::to_vec_pretty(&persisted)
            .map_err(|e| format!("marshaling the share-link store: {e}"))?;
        // 0600: this file holds token hashes and password hashes.
        crate::chartsrepo::write_atomic(&self.path, &data, 0o600, 0o750)
    }

    /// Create a link and return the stored record plus the one-time plaintext
    /// token. The token is not stored anywhere.
    pub fn create(&self, new: NewLink) -> Result<(LinkRecord, String), String> {
        self.require_loaded()?;
        let token = generate_token()?;
        let mut id_bytes = [0u8; 8];
        getrandom::fill(&mut id_bytes).map_err(|e| format!("generating link id: {e}"))?;
        let id = hex_lower(&id_bytes);
        let now = chrono::Utc::now();
        let expires = now
            + chrono::Duration::try_days(i64::from(new.expires_in_days))
                .ok_or_else(|| "expiresInDays is out of range".to_string())?;
        if new.name.trim().is_empty() || new.name.chars().count() > MAX_NAME_LEN {
            return Err("the link name is invalid".to_string());
        }
        if new.path.len() > MAX_PATH_LEN {
            return Err("the link path is too long".to_string());
        }
        if new.kind != "file" && new.kind != "folder" {
            return Err("link kind must be file or folder".to_string());
        }
        if new.expires_in_days == 0 {
            return Err("expiresInDays must be at least 1".to_string());
        }
        if let Some(limit) = new.max_downloads {
            if limit == 0 {
                return Err("maxDownloads must be at least 1".to_string());
            }
        }
        let record = LinkRecord {
            id,
            name: new.name.trim().to_string(),
            creator: new.creator,
            dataset: new.dataset,
            dataset_name: new.dataset_name,
            path: new.path,
            kind: new.kind,
            device: new.device,
            inode: new.inode,
            token_hash: hash_token(&token),
            password_hash: new.password_hash,
            created_at: now.to_rfc3339(),
            expires_at: expires.to_rfc3339(),
            downloads: 0,
            max_downloads: new.max_downloads,
        };
        let mut inner = self.inner.lock().unwrap();
        let mut candidate = Inner {
            links: inner.links.clone(),
            public_dns: inner.public_dns.clone(),
            public_route_pending: inner.public_route_pending,
        };
        if candidate.links.len() >= 10_000 {
            return Err("too many share links exist; revoke an old link first".to_string());
        }
        candidate.links.push(record.clone());
        self.save_locked(&candidate)?;
        *inner = candidate;
        Ok((record, token))
    }

    pub fn list_views(&self, viewer: &str, admin: bool) -> Vec<LinkView> {
        let inner = self.inner.lock().unwrap();
        inner
            .links
            .iter()
            .filter(|link| admin || link.creator == viewer)
            .map(|link| link.view(admin))
            .collect()
    }

    pub fn find_by_id(&self, id: &str) -> Option<LinkRecord> {
        self.inner
            .lock()
            .unwrap()
            .links
            .iter()
            .find(|link| link.id == id)
            .cloned()
    }

    /// Constant-time lookup by plaintext token hash. Unknown and malformed
    /// tokens return `None` without distinguishing why.
    pub fn find_by_token(&self, token: &str) -> Option<LinkRecord> {
        if !is_valid_token(token) {
            return None;
        }
        let provided = hash_token(token);
        let inner = self.inner.lock().unwrap();
        let mut found: Option<LinkRecord> = None;
        for link in &inner.links {
            let equal: bool =
                subtle::ConstantTimeEq::ct_eq(link.token_hash.as_bytes(), provided.as_bytes())
                    .into();
            if equal {
                found = Some(link.clone());
            }
        }
        found
    }

    /// Revoke a link if the caller owns it (or is an admin). Returns the
    /// removed record, or `None` when it is absent or not the caller's link
    /// (the API answers 404 for both).
    pub fn revoke(
        &self,
        id: &str,
        viewer: &str,
        admin: bool,
    ) -> Result<Option<LinkRecord>, String> {
        self.require_loaded()?;
        let mut inner = self.inner.lock().unwrap();
        let Some(pos) = inner.links.iter().position(|link| link.id == id) else {
            return Ok(None);
        };
        if !admin && inner.links[pos].creator != viewer {
            return Ok(None);
        }
        let removed = inner.links[pos].clone();
        let candidate = Inner {
            links: inner
                .links
                .iter()
                .filter(|link| link.id != id)
                .cloned()
                .collect(),
            public_dns: inner.public_dns.clone(),
            public_route_pending: inner.public_route_pending,
        };
        self.save_locked(&candidate)?;
        *inner = candidate;
        Ok(Some(removed))
    }

    /// Count a download atomically against `maxDownloads`. The increment is
    /// persisted before the bytes are served; a failed save leaves the count
    /// unchanged.
    pub fn count_download(&self, id: &str) -> Result<DownloadStart, String> {
        self.require_loaded()?;
        let mut inner = self.inner.lock().unwrap();
        let Some(pos) = inner.links.iter().position(|link| link.id == id) else {
            return Ok(DownloadStart::NotFound);
        };
        if inner.links[pos].download_limit_reached() {
            return Ok(DownloadStart::LimitReached);
        }
        let mut candidate = Inner {
            links: inner.links.clone(),
            public_dns: inner.public_dns.clone(),
            public_route_pending: inner.public_route_pending,
        };
        candidate.links[pos].downloads += 1;
        let count = candidate.links[pos].downloads;
        self.save_locked(&candidate)?;
        *inner = candidate;
        Ok(DownloadStart::Counted(count))
    }

    /// Expire all links at once? Feature-off is enforced by the listener
    /// checking node settings; this helper is for tests/roles.
    pub fn count_all(&self) -> usize {
        self.inner.lock().unwrap().links.len()
    }

    pub fn public_dns(&self) -> Option<DnsState> {
        self.inner.lock().unwrap().public_dns.clone()
    }

    pub fn set_public_dns(&self, dns: Option<DnsState>) -> Result<(), String> {
        self.require_loaded()?;
        let mut inner = self.inner.lock().unwrap();
        if inner.public_dns == dns {
            return Ok(());
        }
        let candidate = Inner {
            links: inner.links.clone(),
            public_dns: dns,
            public_route_pending: inner.public_route_pending,
        };
        self.save_locked(&candidate)?;
        *inner = candidate;
        Ok(())
    }

    /// Whether a public share route still needs deletion/retry.
    pub fn public_route_pending(&self) -> bool {
        self.inner.lock().unwrap().public_route_pending
    }

    pub fn set_public_route_pending(&self, pending: bool) -> Result<(), String> {
        self.require_loaded()?;
        let mut inner = self.inner.lock().unwrap();
        if inner.public_route_pending == pending {
            return Ok(());
        }
        let candidate = Inner {
            links: inner.links.clone(),
            public_dns: inner.public_dns.clone(),
            public_route_pending: pending,
        };
        self.save_locked(&candidate)?;
        *inner = candidate;
        Ok(())
    }
}

/// Resolve the requested link lifetime in days against the admin maximum.
/// `None` uses 7 days (or the configured maximum if it is lower).
pub fn resolve_expiry_days(requested: Option<u32>, max_expiry_days: u32) -> Result<u32, String> {
    let max = max_expiry_days.max(1);
    match requested {
        Some(0) => Err("expiresInDays must be at least 1".to_string()),
        Some(days) if days > max => Err(format!(
            "expiresInDays must be at most {max} (the admin maximum)"
        )),
        Some(days) => Ok(days),
        None => Ok(DEFAULT_EXPIRY_DAYS.min(max)),
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    hex_lower(&digest)
}

/// Generate a 256-bit token rendered as 64 lowercase hex characters.
pub fn generate_token() -> Result<String, String> {
    let mut bytes = [0u8; TOKEN_BYTES];
    getrandom::fill(&mut bytes).map_err(|e| format!("generating share token: {e}"))?;
    Ok(hex_lower(&bytes))
}

/// Exactly 64 lowercase hex characters (256 bits of entropy).
pub fn is_valid_token(token: &str) -> bool {
    token.len() == TOKEN_LEN
        && token
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn hash_token(token: &str) -> String {
    sha256_hex(token.as_bytes())
}

/// RFC 2104 HMAC-SHA256, lowercase hex. Kept local so the share listener can
/// sign its per-link cookies without adding another dependency.
pub fn hmac_sha256_hex(key: &[u8], message: &[u8]) -> String {
    const BLOCK: usize = 64;
    let mut normalized = [0u8; BLOCK];
    if key.len() > BLOCK {
        let digest = Sha256::digest(key);
        normalized[..digest.len()].copy_from_slice(&digest);
    } else {
        normalized[..key.len()].copy_from_slice(key);
    }
    let mut inner_pad = [0x36u8; BLOCK];
    let mut outer_pad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        inner_pad[i] ^= normalized[i];
        outer_pad[i] ^= normalized[i];
    }
    let mut inner = Sha256::new();
    inner.update(inner_pad);
    inner.update(message);
    let inner_digest = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(outer_pad);
    outer.update(inner_digest);
    hex_lower(&outer.finalize())
}

/// Sign a share-listener cookie value with a key derived from the API's
/// proxy secret (never the token, which the URL holder knows).
pub fn cookie_mac(secret: &str, message: &str) -> String {
    let key = Sha256::digest(format!("naslos-share-cookie:{secret}").as_bytes());
    hmac_sha256_hex(&key, message.as_bytes())
}

/// Constant-time string comparison for cookie values.
pub fn constant_time_eq(left: &str, right: &str) -> bool {
    use subtle::ConstantTimeEq;
    left.len() == right.len() && bool::from(left.as_bytes().ct_eq(right.as_bytes()))
}

fn argon2_instance() -> Argon2<'static> {
    #[cfg(test)]
    {
        Argon2::new(
            Algorithm::Argon2id,
            Version::V0x13,
            Params::new(4 * 1024, 1, 1, None).expect("test argon2 params"),
        )
    }
    #[cfg(not(test))]
    {
        Argon2::new(Algorithm::Argon2id, Version::V0x13, Params::default())
    }
}

/// Hash a share-link password with Argon2id (random 16-byte salt).
pub fn hash_password(password: &str) -> Result<String, String> {
    let mut salt_bytes = [0u8; 16];
    getrandom::fill(&mut salt_bytes).map_err(|e| format!("generating password salt: {e}"))?;
    let salt =
        SaltString::encode_b64(&salt_bytes).map_err(|e| format!("encoding password salt: {e}"))?;
    argon2_instance()
        .hash_password(password.as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(|e| format!("hashing the link password: {e}"))
}

/// Verify a password against a stored Argon2id PHC string.
pub fn verify_password(password: &str, encoded: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(encoded) else {
        return false;
    };
    argon2_instance()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

/// Whether a stored password hash is a valid Argon2id PHC string.
pub fn password_hash_is_argon2id(encoded: &str) -> bool {
    encoded.starts_with("$argon2id$") && PasswordHash::new(encoded).is_ok()
}

struct Bucket {
    tokens: f64,
    last: Instant,
}

/// Simple in-memory token-bucket rate limiter.
pub struct RateLimiter {
    capacity: f64,
    refill_per_sec: f64,
    buckets: Mutex<HashMap<String, Bucket>>,
}

impl RateLimiter {
    pub fn per_minute(limit: usize) -> Self {
        let capacity = limit.max(1) as f64;
        Self {
            capacity,
            refill_per_sec: capacity / 60.0,
            buckets: Mutex::new(HashMap::new()),
        }
    }

    pub fn allow(&self, key: &str) -> bool {
        let now = Instant::now();
        let mut buckets = self.buckets.lock().unwrap();
        if buckets.len() > 4096 {
            buckets.retain(|_, bucket| {
                now.saturating_duration_since(bucket.last) < Duration::from_secs(600)
            });
        }
        let bucket = buckets.entry(key.to_string()).or_insert_with(|| Bucket {
            tokens: self.capacity,
            last: now,
        });
        let elapsed = now.saturating_duration_since(bucket.last).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * self.refill_per_sec).min(self.capacity);
        bucket.last = now;
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

struct Backoff {
    failures: u32,
    blocked_until: Option<Instant>,
}

/// In-memory password backoff keyed by link + client IP.
pub struct PasswordBackoff {
    entries: Mutex<HashMap<String, Backoff>>,
}

impl Default for PasswordBackoff {
    fn default() -> Self {
        Self::new()
    }
}

impl PasswordBackoff {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// Seconds until another attempt is allowed, or `0` when allowed now.
    pub fn retry_after(&self, key: &str) -> u64 {
        let now = Instant::now();
        let entries = self.entries.lock().unwrap();
        entries
            .get(key)
            .and_then(|entry| {
                entry
                    .blocked_until
                    .and_then(|until| until.checked_duration_since(now))
                    .map(|d| d.as_secs().max(1))
            })
            .unwrap_or(0)
    }

    /// Record a failed attempt and return the backoff delay applied (seconds).
    pub fn record_failure(&self, key: &str) -> u64 {
        let now = Instant::now();
        let mut entries = self.entries.lock().unwrap();
        if entries.len() > 4096 {
            entries.retain(|_, entry| {
                entry
                    .blocked_until
                    .map(|until| until > now)
                    .unwrap_or(false)
            });
        }
        let entry = entries.entry(key.to_string()).or_insert(Backoff {
            failures: 0,
            blocked_until: None,
        });
        entry.failures = entry.failures.saturating_add(1);
        if entry.failures >= PASSWORD_MAX_FAILURES {
            let over = entry.failures - PASSWORD_MAX_FAILURES;
            let delay = 1u64 << over.min(8);
            let delay = delay.min(300);
            entry.blocked_until = Some(now + Duration::from_secs(delay));
            delay
        } else {
            0
        }
    }

    pub fn reset(&self, key: &str) {
        self.entries.lock().unwrap().remove(key);
    }
}

/// The latest counted download session for one link (FR-LINK-07): a cookie
/// from an older counted download cannot be reused for Range continuations.
pub struct DownloadSession {
    pub cookie: String,
    pub expires_at: Instant,
    /// Next byte offset a Range continuation may request, or `None` when the
    /// counted download has already reached the end of the response.
    pub next_start: Option<u64>,
}

/// In-memory per-process limits for the share listener. None of this state is
/// persisted: a restart resets limits and the concurrent cap (links remain).
pub struct Runtime {
    pub ip_limiter: RateLimiter,
    pub link_limiter: RateLimiter,
    pub password_backoff: PasswordBackoff,
    pub downloads: std::sync::Arc<tokio::sync::Semaphore>,
    pub download_sessions: Mutex<HashMap<String, DownloadSession>>,
    /// Global cap on in-flight Argon2id hash/verify blocking tasks.
    pub argon2: std::sync::Arc<tokio::sync::Semaphore>,
    /// Per-`(token_hash, ip)` attempt lock so concurrent guesses are checked and
    /// recorded one at a time and cannot race past the backoff window.
    password_locks: Mutex<HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
    /// Per-user budget for password-protected link creation.
    pub create_password_limiter: RateLimiter,
}

impl Default for Runtime {
    fn default() -> Self {
        Self {
            ip_limiter: RateLimiter::per_minute(PER_IP_PER_MINUTE),
            link_limiter: RateLimiter::per_minute(PER_LINK_PER_MINUTE),
            password_backoff: PasswordBackoff::new(),
            downloads: std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_DOWNLOADS)),
            download_sessions: Mutex::new(HashMap::new()),
            argon2: std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_ARGON2)),
            password_locks: Mutex::new(HashMap::new()),
            create_password_limiter: RateLimiter::per_minute(PASSWORD_LINK_CREATE_PER_MINUTE),
        }
    }
}

impl Runtime {
    pub fn for_test() -> Self {
        Self::default()
    }

    /// Serialize password verification attempts for one `(token_hash, ip)`
    /// key. The returned guard must be held while checking backoff, verifying
    /// the password and recording the outcome.
    pub async fn lock_password_attempt(&self, key: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.password_locks.lock().unwrap();
            if locks.len() > 4096 {
                locks.retain(|_, entry| std::sync::Arc::strong_count(entry) > 1);
            }
            locks
                .entry(key.to_string())
                .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        lock.lock_owned().await
    }
}

/// Key for per-link + per-IP password backoff.
pub fn password_backoff_key(link_key: &str, ip: &str) -> String {
    format!("{link_key}:{ip}")
}

/// Whether a link's public DNS state is an error (used by settings status).
pub fn dns_error(dns: Option<&DnsState>) -> Option<String> {
    dns.and_then(|state| {
        if state.status == "error" && !state.error.is_empty() {
            Some(state.error.clone())
        } else {
            None
        }
    })
}

/// Join a relative path safely for display (no leading slash, no traversal).
pub fn clean_link_path(path: &str) -> Result<String, String> {
    let trimmed = path.trim().trim_matches('/');
    if trimmed.len() > MAX_PATH_LEN {
        return Err("path is too long".to_string());
    }
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let mut parts = Vec::new();
    for part in trimmed.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err("path must not contain empty, . or .. segments".to_string());
        }
        parts.push(part);
    }
    Ok(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_link() -> NewLink {
        NewLink {
            name: "notes.txt".into(),
            creator: "alice".into(),
            dataset: "ds-1".into(),
            dataset_name: "tank/docs".into(),
            path: "notes.txt".into(),
            kind: "file".into(),
            device: 7,
            inode: 42,
            password_hash: None,
            expires_in_days: 7,
            max_downloads: None,
        }
    }

    #[test]
    fn token_is_256_bits_and_store_never_keeps_plaintext() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("share-links.json");
        let store = Store::new(path.to_str().unwrap());
        let (record, token) = store.create(new_link()).unwrap();
        assert_eq!(token.len(), TOKEN_LEN);
        assert!(is_valid_token(&token));
        assert_eq!(hash_token(&token).len(), 64);
        assert_eq!(record.token_hash, hash_token(&token));
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            !raw.contains(&token),
            "plaintext token must never be stored"
        );
        assert!(raw.contains(&record.token_hash));
        let mode = std::fs::metadata(&path).unwrap().permissions();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(mode.mode() & 0o777, 0o600);
        assert_eq!(store.find_by_token(&token).unwrap().id, record.id);
        assert!(store.find_by_token(&"0".repeat(64)).is_none());
        assert!(store.find_by_token("short").is_none());
    }

    #[test]
    fn tokens_are_unique_and_valid_shape() {
        let a = generate_token().unwrap();
        let b = generate_token().unwrap();
        assert_ne!(a, b);
        assert!(is_valid_token(&a));
        assert!(!is_valid_token(&a.to_uppercase()));
        assert!(find_no_hex(&a));
    }

    fn find_no_hex(token: &str) -> bool {
        !token.bytes().any(|b| b.is_ascii_uppercase())
    }

    #[test]
    fn password_hashes_use_argon2id() {
        let hash = hash_password("correct horse").unwrap();
        assert!(password_hash_is_argon2id(&hash));
        assert!(verify_password("correct horse", &hash));
        assert!(!verify_password("wrong", &hash));
        let other = hash_password("correct horse").unwrap();
        assert_ne!(hash, other, "each hash has a fresh salt");
    }

    #[test]
    fn expiry_defaults_to_seven_and_honours_maximum() {
        assert_eq!(resolve_expiry_days(None, 90).unwrap(), 7);
        assert_eq!(resolve_expiry_days(None, 3).unwrap(), 3);
        assert_eq!(resolve_expiry_days(Some(30), 90).unwrap(), 30);
        assert!(resolve_expiry_days(Some(91), 90).is_err());
        assert!(resolve_expiry_days(Some(0), 90).is_err());
    }

    #[test]
    fn expiry_is_fail_closed_and_limits_count_atomically() {
        let store = Store::for_test();
        let mut link = new_link();
        link.expires_in_days = 1;
        link.max_downloads = Some(2);
        let (record, _token) = store.create(link).unwrap();
        assert!(!record.is_expired(chrono::Utc::now()));
        assert!(!record.download_limit_reached());
        assert_eq!(
            store.count_download(&record.id).unwrap(),
            DownloadStart::Counted(1)
        );
        assert_eq!(
            store.count_download(&record.id).unwrap(),
            DownloadStart::Counted(2)
        );
        assert_eq!(
            store.count_download(&record.id).unwrap(),
            DownloadStart::LimitReached
        );
        assert_eq!(
            store.count_download("missing").unwrap(),
            DownloadStart::NotFound
        );
        let mut bad = record.clone();
        bad.expires_at = "not-a-date".into();
        assert!(bad.is_expired(chrono::Utc::now()));
    }

    #[test]
    fn revoke_enforces_owner_or_admin() {
        let store = Store::for_test();
        let (record, _) = store.create(new_link()).unwrap();
        assert!(store.revoke(&record.id, "bob", false).unwrap().is_none());
        assert_eq!(store.count_all(), 1);
        assert!(store.revoke(&record.id, "admin", true).unwrap().is_some());
        assert_eq!(store.count_all(), 0);
    }

    #[test]
    fn corrupt_store_refuses_mutations_and_is_backed_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("share-links.json");
        let corrupt = b"[not json";
        std::fs::write(&path, corrupt).unwrap();
        let store = Store::new(path.to_str().unwrap());
        assert!(!store.loaded());
        assert!(store.require_loaded().is_err());
        assert!(store.create(new_link()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), corrupt);
        let backups: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".corrupt-"))
            .collect();
        assert_eq!(backups.len(), 1);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            backups[0].metadata().unwrap().permissions().mode() & 0o777,
            0o600,
            "corrupt-store backup must be owner-only"
        );
    }

    #[test]
    fn atomic_save_leaves_no_temp_files_and_preserves_public_dns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("share-links.json");
        let store = Store::new(path.to_str().unwrap());
        let (record, _) = store.create(new_link()).unwrap();
        let dns = DnsState {
            fqdn: "share.example.test".into(),
            status: "ok".into(),
            target: "nas.example.test".into(),
            owned: true,
            ..Default::default()
        };
        store.set_public_dns(Some(dns.clone())).unwrap();
        assert_eq!(store.public_dns(), Some(dns));
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["share-links.json"]);
        let reloaded = Store::new(path.to_str().unwrap());
        assert!(reloaded.loaded());
        assert_eq!(reloaded.count_all(), 1);
        assert_eq!(
            reloaded.find_by_id(&record.id).unwrap().token_hash,
            record.token_hash
        );
    }

    #[test]
    fn rate_limiter_and_password_backoff_bite() {
        let limiter = RateLimiter::per_minute(3);
        assert!(limiter.allow("ip"));
        assert!(limiter.allow("ip"));
        assert!(limiter.allow("ip"));
        assert!(!limiter.allow("ip"));
        assert!(limiter.allow("other-ip"));
        let backoff = PasswordBackoff::new();
        for _ in 0..PASSWORD_MAX_FAILURES - 1 {
            assert_eq!(backoff.record_failure("k"), 0);
            assert_eq!(backoff.retry_after("k"), 0);
        }
        assert!(backoff.record_failure("k") > 0);
        assert!(backoff.retry_after("k") > 0);
        backoff.reset("k");
        assert_eq!(backoff.retry_after("k"), 0);
    }

    #[test]
    fn path_cleaning_rejects_traversal() {
        assert_eq!(clean_link_path("").unwrap(), "");
        assert_eq!(clean_link_path("/a/b/").unwrap(), "a/b");
        assert!(clean_link_path("a/../b").is_err());
        assert!(clean_link_path("a//b").is_err());
    }
}
