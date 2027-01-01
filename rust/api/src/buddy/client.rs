//! Buddy sender client (port of `api/internal/buddy/client.go`).
//!
//! A sender pushes backups the receiver cannot read: it seals each chunk, uploads
//! only what is missing, then publishes a signed manifest. The same client drives
//! restores, verifying the signature, the chain's contiguity and every chunk's
//! digest against the signed manifest.

use base64::Engine;
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::io::AsyncRead;

use super::auth::{body_digest, sign_request_for};
use super::envelope::{new_stream_prefix, Manifest, ENVELOPE_VERSION};
use super::keys::Identity;
use super::peers::validate_source;
use super::transfer::{
    build_restore_sequence, push_with, restore_chain, ChunkSource, ChunkStore, PushPolicy,
    RestorePolicy, SequenceAnchor,
};

/// The Buddy receiver's manifest (and response body) cap.
pub const MAX_MANIFEST_BYTES: usize = 16 << 20;
pub const CHAIN_STATE_VERSION: i32 = 1;

/// The receiver's identity and stored state, as returned by `/status`.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Status {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub receiver: String,
    /// Per-instance signing audience (R-017). Older receivers omit it, so the
    /// client falls back to `receiver` for compatibility.
    #[serde(default)]
    pub audience: String,
    #[serde(default, rename = "keyId")]
    pub key_id: String,
    #[serde(default, rename = "freeBytes")]
    pub free_bytes: i64,
    #[serde(default, rename = "usedBytes")]
    pub used_bytes: i64,
    #[serde(default, rename = "quotaBytes")]
    pub quota_bytes: i64,
    #[serde(default, rename = "lastBackup")]
    pub last_backup: Option<DateTime<Utc>>,
    #[serde(default)]
    pub sources: Vec<String>,
    #[serde(default)]
    pub chains: HashMap<String, String>,
    #[serde(default, rename = "enrollOpen")]
    pub enroll_open: bool,
    #[serde(default)]
    pub peers: Vec<String>,
    #[serde(default, rename = "serverTime")]
    pub server_time: Option<DateTime<Utc>>,
    #[serde(default, rename = "protocolVersion")]
    pub protocol_version: i32,
}

/// One stored chain of a source.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ChainSummary {
    pub chain: String,
    pub kind: String,
    #[serde(rename = "createdAt", default)]
    pub created_at: Option<DateTime<Utc>>,
    #[serde(rename = "fromSnapshot", default)]
    pub from_snapshot: String,
    #[serde(rename = "toSnapshot", default)]
    pub to_snapshot: String,
    #[serde(rename = "fromGUID", default)]
    pub from_guid: String,
    #[serde(rename = "toGUID", default)]
    pub to_guid: String,
    #[serde(default)]
    pub chunks: usize,
    /// The publish sequence carried by the signed manifest.
    #[serde(default)]
    pub sequence: u64,
}

/// A stored chunk's digest and nonce generation.
#[derive(Debug, Clone, Default)]
pub struct StoredChunk {
    pub digest: String,
    pub generation: u16,
}

/// One progress tick of a push.
#[derive(Debug, Clone, Default)]
pub struct PushProgress {
    pub chunk: i64,
    pub plain_bytes: i64,
    pub sealed_bytes: i64,
    pub uploaded: usize,
    pub skipped: usize,
}

/// The outcome of a push.
#[derive(Debug, Clone, Default)]
pub struct PushResult {
    pub source: String,
    pub chain: String,
    pub chunks: usize,
    pub uploaded: usize,
    pub skipped: usize,
    pub plain_bytes: i64,
    pub sealed_bytes: i64,
    pub pruned_chains: usize,
    pub short_tail: bool,
    pub state: Option<ChainState>,
    pub manifest: Option<Manifest>,
}

/// Options for a push.
#[allow(clippy::type_complexity)]
pub struct PushOptions<'a> {
    pub source: &'a str,
    pub kind: &'a str,
    pub reader: &'a mut (dyn AsyncRead + Unpin + Send),
    pub state: Option<ChainState>,
    pub from_snapshot: &'a str,
    pub to_snapshot: &'a str,
    pub from_guid: &'a str,
    pub to_guid: &'a str,
    pub prune_keep: usize,
    pub progress: Option<&'a (dyn Fn(PushProgress) + Send + Sync)>,
    pub before_publish: Option<&'a (dyn Fn(&PushResult) -> Result<(), String> + Send + Sync)>,
    /// Persist the chain state (including the bumped nonce generation) before
    /// any chunk is sealed/uploaded. Required, not optional: a failed upload
    /// must never re-use a generation for a different plaintext, and an
    /// optional field lets a caller forget that guarantee.
    pub save_state: &'a (dyn Fn(&ChainState) -> Result<(), String> + Send + Sync),
}

/// The outcome of a restore.
#[derive(Debug, Clone, Default)]
pub struct RestoreResult {
    pub source: String,
    pub chain: String,
    pub chunks: usize,
    pub plain_bytes: i64,
    pub manifest: Option<Manifest>,
}

/// Options for a restore.
pub struct RestoreOptions<'a> {
    pub source: &'a str,
    pub chain: &'a str,
    pub out: &'a mut (dyn tokio::io::AsyncWrite + Unpin + Send),
    pub progress: Option<&'a (dyn Fn(i64, usize, i64) + Send + Sync)>,
    pub skip_signature_check: bool,
    /// The sequence the caller validated in `restore_sequence`. When set, a
    /// receiver that swaps in a different (older) manifest is refused.
    pub expected_sequence: Option<u64>,
    /// The chain summary the caller resolved before restoring (from
    /// `restore_sequence`/`chains`). The receiver supplies that summary without
    /// a signature, so every field is cross-checked against the signed
    /// manifest before a single plaintext byte is written: a receiver cannot
    /// pair a signed manifest with a different unsigned listing entry.
    pub expected_from_guid: &'a str,
    pub expected_to_guid: &'a str,
    pub expected_kind: &'a str,
    pub expected_from_snapshot: &'a str,
    pub expected_to_snapshot: &'a str,
}

/// Resume state for an interrupted push. Holds the chain's DEK, so it is as
/// sensitive as the identity and must be stored 0600.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ChainState {
    pub version: i32,
    pub source: String,
    pub chain: String,
    pub kind: String,
    pub dek: String,
    pub prefix: String,
    #[serde(default)]
    pub generation: u16,
    #[serde(rename = "startedAt", default)]
    pub started_at: Option<DateTime<Utc>>,
    /// Last chunk index handled by this attempt. Persisted with the resume
    /// state so an interrupted push records where it stopped (R-059).
    #[serde(rename = "resumeIndex", default)]
    pub resume_index: i64,
}

impl ChainState {
    /// Start a fresh chain segment for a source.
    pub fn new(source: &str, kind: &str) -> Result<Self, String> {
        validate_source(source)?;
        let kind = if kind.is_empty() { "tar" } else { kind };
        let mut id = [0u8; 8];
        getrandom::fill(&mut id).map_err(|e| format!("generating chain id: {e}"))?;
        let dek = super::envelope::generate_dek()?;
        let prefix = new_stream_prefix()?;
        Ok(Self {
            version: CHAIN_STATE_VERSION,
            source: source.to_string(),
            chain: id.iter().map(|b| format!("{b:02x}")).collect(),
            kind: kind.to_string(),
            dek: base64::engine::general_purpose::STANDARD.encode(dek),
            prefix: base64::engine::general_purpose::STANDARD.encode(prefix),
            generation: 0,
            started_at: Some(Utc::now()),
            resume_index: -1,
        })
    }

    pub fn load(path: &str) -> Result<Self, String> {
        let data = std::fs::read(path).map_err(|e| e.to_string())?;
        serde_json::from_slice(&data).map_err(|e| format!("parsing chain state {path}: {e}"))
    }

    pub fn save(&self, path: &str) -> Result<(), String> {
        let data = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        let dir = std::path::Path::new(path)
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        if dir != std::path::Path::new(".") {
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        }
        let tmp = dir.join(".chain.tmp");
        crate::chartsrepo::write_atomic(&tmp.display().to_string(), &data, 0o600, 0o700)?;
        std::fs::rename(&tmp, path).map_err(|e| e.to_string())
    }

    pub(crate) fn dek(&self) -> Result<Vec<u8>, String> {
        let dek = base64::engine::general_purpose::STANDARD
            .decode(&self.dek)
            .map_err(|e| format!("decoding chain key: {e}"))?;
        if dek.len() != 32 {
            return Err(format!("chain key must be 32 bytes, got {}", dek.len()));
        }
        Ok(dek)
    }

    pub(crate) fn prefix(&self) -> Result<Vec<u8>, String> {
        let prefix = base64::engine::general_purpose::STANDARD
            .decode(&self.prefix)
            .map_err(|e| format!("decoding stream prefix: {e}"))?;
        if prefix.len() != 6 {
            return Err("stream prefix must be 6 bytes".to_string());
        }
        Ok(prefix)
    }
}

/// Guard the chain id that goes into URLs.
pub fn valid_chain_id(chain: &str) -> Result<(), String> {
    if chain.is_empty() {
        return Err("chain id is required".to_string());
    }
    if chain.len() > 64 {
        return Err("chain id must be 64 characters or fewer".to_string());
    }
    if !chain
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
    {
        return Err(format!(
            "invalid chain id {chain:?}: use lowercase letters and digits"
        ));
    }
    Ok(())
}

#[derive(Default)]
struct AudienceCache {
    audience: String,
    known: bool,
}

/// Refuse a restore sequence that is incomplete, non-contiguous, out of order,
/// or older than what this instance last published (SEC-2026-C3 / PF-H3).
pub fn validate_restore_sequence(
    source: &str,
    sequence: &[ChainSummary],
    last_published: u64,
) -> Result<(), String> {
    if sequence.is_empty() {
        return Err(format!("no backup of {source} is stored here"));
    }
    let base = &sequence[0];
    if !base.from_guid.is_empty() {
        return Err(format!(
            "refusing to restore: chain {} is incremental but starts at GUID {}, and the chain that produced it is missing",
            base.chain, base.from_guid
        ));
    }
    let mut seen = std::collections::HashSet::new();
    for chain in sequence {
        if !seen.insert(chain.chain.as_str()) {
            return Err(format!(
                "refusing to restore: the chain history of {source} repeats chain {}",
                chain.chain
            ));
        }
    }
    for pair in sequence.windows(2) {
        let (previous, next) = (&pair[0], &pair[1]);
        if previous.to_guid.is_empty() || next.from_guid != previous.to_guid {
            return Err(format!(
                "refusing to restore: the sequence is not contiguous (chain {} ends at {:?}, chain {} starts at {:?})",
                previous.chain, previous.to_guid, next.chain, next.from_guid
            ));
        }
        if next.sequence <= previous.sequence {
            return Err(format!(
                "refusing to restore: sequence {} for chain {} does not follow {} for chain {}",
                next.sequence, next.chain, previous.sequence, previous.chain
            ));
        }
    }
    let latest = sequence.last().map(|c| c.sequence).unwrap_or(0);
    if last_published > 0 && latest < last_published {
        return Err(format!(
            "refusing to restore: the receiver's newest stored sequence for {source} is {latest}, but this instance published {last_published}; the receiver is stale or withholding chains"
        ));
    }
    Ok(())
}

/// Apply the publish-sequence withholding check without breaking an explicit
/// restore of an older chain: a receiver that still advertises a chain at or
/// above `last_published` is honest and may restore the older chain, while a
/// receiver hiding every newer chain is still rejected as stale/withholding.
fn validate_restore_sequence_with_policy(
    source: &str,
    sequence: &[ChainSummary],
    last_published: u64,
    automatic: bool,
    receiver_honest: bool,
) -> Result<(), String> {
    if last_published == 0 {
        return validate_restore_sequence(source, sequence, 0);
    }
    let latest = sequence.last().map(|c| c.sequence).unwrap_or(0);
    if latest >= last_published {
        return validate_restore_sequence(source, sequence, last_published);
    }
    if automatic {
        return validate_restore_sequence(source, sequence, last_published);
    }
    if !receiver_honest {
        return validate_restore_sequence(source, sequence, last_published);
    }
    validate_restore_sequence(source, sequence, 0)
}

/// A buddy sender.
pub struct Client {
    pub identity: Arc<Identity>,
    pub base_url: String,
    http: reqwest::Client,
    pub sequence_dir: String,
    audience: tokio::sync::Mutex<AudienceCache>,
    /// Cached loopback decision for `base_url`: 0 undecided, 1 = the receiver
    /// is this very node (dial the loopback listener), 2 = a real remote.
    self_dial: std::sync::atomic::AtomicU8,
}

/// The node's own address, injected by the chart via the downward API.
/// Unset (the CLI, local dev) means "never rewrite".
fn node_ip() -> Option<std::net::IpAddr> {
    std::env::var("NASLOS_NODE_IP").ok()?.parse().ok()
}

/// The port this process's own HTTP listener answers on.
fn loopback_port() -> u16 {
    std::env::var("NASLOS_API_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8080)
}

/// Split `scheme://authority` off the front of a URL; the remainder
/// (path, query, fragment) is returned as-is.
fn split_authority(url: &str) -> Option<(String, String)> {
    let (scheme, rest) = url.split_once("://")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    Some((
        format!("{scheme}://{}", &rest[..end]),
        rest[end..].to_string(),
    ))
}

/// Whether a receiver base URL points back at this node. Only the Traefik
/// entryports count (443 for https, 80 for http — an explicit other port is
/// a different listener, e.g. a standalone receiver, and stays remote).
/// Public so the roundtrip test can pin the entryport rule directly.
pub async fn base_points_at_node(base: &str, node: std::net::IpAddr) -> bool {
    let Some((authority, _)) = split_authority(base) else {
        return false;
    };
    let authority = authority.split_once("://").map(|x| x.1).unwrap_or("");
    let (host, port) = match authority.rsplit_once(':') {
        // An IPv6 literal contains ']'; those URL shapes are not this
        // node's, treat them as remote.
        Some((h, p)) if !h.contains(']') => (h, p),
        _ => (authority, ""),
    };
    let https = base.starts_with("https://");
    let port: u16 = if port.is_empty() {
        if https {
            443
        } else {
            80
        }
    } else {
        match port.parse() {
            Ok(p) => p,
            Err(_) => return false,
        }
    };
    if port != if https { 443 } else { 80 } {
        return false;
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return ip == node;
    }
    match tokio::net::lookup_host(format!("{host}:{port}")).await {
        Ok(addrs) => addrs.into_iter().any(|a| a.ip() == node),
        Err(_) => false,
    }
}

impl Client {
    pub fn new(base_url: &str, identity: Arc<Identity>) -> Self {
        Self {
            identity,
            base_url: base_url.trim_end_matches('/').to_string(),
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(300))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap_or_default(),
            sequence_dir: String::new(),
            audience: tokio::sync::Mutex::new(AudienceCache::default()),
            self_dial: std::sync::atomic::AtomicU8::new(0),
        }
    }

    /// The base URL to dial. A receiver that resolves back to this very
    /// node is dialed through the API's own loopback listener instead of
    /// the node's hostPort: Cilium's hostPort plumbing is not reachable
    /// from pods on the same node, so a self-send through the public URL
    /// would time out. The receiver's Ed25519 auth is untouched — the
    /// signature covers the path, never the host — so this is a pure
    /// transport shortcut that serves the exact same routes.
    async fn dial_base(&self) -> String {
        let Some(node) = node_ip() else {
            return self.base_url.clone();
        };
        match self.self_dial.load(std::sync::atomic::Ordering::Relaxed) {
            1 => return self.loopback_base(),
            2 => return self.base_url.clone(),
            _ => {}
        }
        let self_dial = if base_points_at_node(&self.base_url, node).await {
            1
        } else {
            2
        };
        self.self_dial
            .store(self_dial, std::sync::atomic::Ordering::Relaxed);
        if self_dial == 1 {
            self.loopback_base()
        } else {
            self.base_url.clone()
        }
    }

    /// The loopback rewrite of `base_url`: same path, authority replaced
    /// with this process's own listener.
    fn loopback_base(&self) -> String {
        match split_authority(&self.base_url) {
            Some((_, rest)) => format!("http://127.0.0.1:{}{}", loopback_port(), rest),
            None => self.base_url.clone(),
        }
    }

    fn sequence_path(&self, source: &str) -> Option<std::path::PathBuf> {
        if self.sequence_dir.is_empty() {
            return None;
        }
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(format!("{}|{source}", self.base_url).as_bytes());
        let digest = h.finalize();
        let name: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
        Some(std::path::Path::new(&self.sequence_dir).join(format!("{name}.seq")))
    }

    fn last_published_sequence(&self, source: &str) -> Result<u64, String> {
        let Some(path) = self.sequence_path(source) else {
            return Ok(0);
        };
        match std::fs::read_to_string(&path) {
            Ok(raw) => raw
                .trim()
                .parse()
                .map_err(|e| format!("parsing the stored publish sequence for {source}: {e}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
            Err(e) => Err(e.to_string()),
        }
    }

    fn record_published_sequence(&self, source: &str, seq: u64) -> Result<(), String> {
        let Some(path) = self.sequence_path(source) else {
            return Ok(());
        };
        let dir = path.parent().unwrap_or_else(|| std::path::Path::new("."));
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        crate::chartsrepo::write_atomic(
            &path.display().to_string(),
            format!("{seq}\n").as_bytes(),
            0o600,
            0o700,
        )
    }

    async fn do_request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: &[u8],
    ) -> Result<(Vec<u8>, u16), String> {
        let audience = self.audience_for(path).await?;
        self.send(method, path, body, &audience).await
    }

    async fn audience_for(&self, path: &str) -> Result<String, String> {
        let mut cache = self.audience.lock().await;
        if !cache.audience.is_empty() {
            return Ok(cache.audience.clone());
        }
        if path == "/status" {
            return Ok(String::new());
        }
        if cache.known {
            return Ok(String::new());
        }
        // Discover the receiver identity from the read-only /status.
        let result = self.send(reqwest::Method::GET, "/status", b"", "").await;
        cache.known = true;
        match result {
            Ok((data, _)) => {
                if let Ok(status) = serde_json::from_slice::<Status>(&data) {
                    cache.audience = if status.audience.is_empty() {
                        status.receiver
                    } else {
                        status.audience
                    };
                }
                Ok(cache.audience.clone())
            }
            Err(_) => Ok(String::new()),
        }
    }

    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        body: &[u8],
        audience: &str,
    ) -> Result<(Vec<u8>, u16), String> {
        // Sign the full URI (prefix included): the receiver rebuilds the path it
        // signed, so a prefix-stripping proxy cannot change what it means.
        let signed_path = format!("{}{}", super::PATH_PREFIX, path);
        let uri = format!("{}{}", self.dial_base().await, signed_path);
        let digest = body_digest(body);

        // The receiver may refuse with "too many unexpired signed requests
        // for this key; retry after the replay window" while its replay
        // cache is full (NONCE_TTL is a sliding window). The refusal is
        // explicitly retryable and the request was never accepted, so
        // re-issue it with a FRESH nonce and timestamp, backing off to let
        // the window drain — otherwise a send that outruns the receiver's
        // nonce budget dies mid-chain. Every other error is final.
        const REPLAY_BACKOFF_SECS: [u64; 6] = [2, 5, 10, 20, 40, 60];
        let mut attempt = 0usize;
        loop {
            let auth = sign_request_for(
                &self.identity,
                method.as_str(),
                &signed_path,
                &digest,
                audience,
                Utc::now(),
            )?;
            let mut rb = self
                .http
                .request(method.clone(), &uri)
                .header(super::auth::HEADER_KEY_ID, auth.key_id)
                .header(super::auth::HEADER_TIMESTAMP, auth.timestamp)
                .header(super::auth::HEADER_NONCE, auth.nonce)
                .header(super::auth::HEADER_SIGNATURE, auth.signature);
            if !body.is_empty() {
                rb = rb
                    .header("Content-Type", "application/json")
                    .body(body.to_vec());
            }
            let mut resp = rb.send().await.map_err(|e| e.to_string())?;
            let status = resp.status().as_u16();
            // Read the body incrementally and stop at the cap instead of
            // buffering whatever the receiver (or a proxy) sends (R-059).
            let mut bytes = Vec::new();
            while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
                if bytes.len().saturating_add(chunk.len()) > MAX_MANIFEST_BYTES {
                    return Err(format!(
                        "{} {path}: response exceeded the {MAX_MANIFEST_BYTES}-byte cap",
                        method.as_str()
                    ));
                }
                bytes.extend_from_slice(&chunk);
            }
            if status == 401
                && attempt < REPLAY_BACKOFF_SECS.len()
                && String::from_utf8_lossy(&bytes).contains("retry after the replay window")
            {
                let wait = REPLAY_BACKOFF_SECS[attempt];
                tracing::warn!(
                    "buddy: the receiver's replay window is full; retrying {} {path} in {wait}s",
                    method.as_str()
                );
                attempt += 1;
                tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
                continue;
            }
            if !(200..300).contains(&status) {
                // Only a 2xx means the receiver applied the request. A 3xx in
                // particular means the request was answered by something else
                // (a redirecting proxy or a misconfigured receiver), so
                // counting it as success would prune the resume state for a
                // backup that does not exist (B-10).
                let detail = if (300..400).contains(&status) {
                    format!(
                        "unexpected HTTP {status} (redirects are not followed and never count as success)"
                    )
                } else {
                    describe_error(status, &bytes)
                };
                return Err(format!("{} {path}: {detail}", method.as_str()));
            }
            return Ok((bytes.to_vec(), status));
        }
    }

    pub async fn status(&self) -> Result<Status, String> {
        let (data, _) = self
            .do_request(reqwest::Method::GET, "/status", b"")
            .await?;
        let status: Status =
            serde_json::from_slice(&data).map_err(|e| format!("parsing status: {e}"))?;
        let mut cache = self.audience.lock().await;
        cache.audience = if status.audience.is_empty() {
            status.receiver.clone()
        } else {
            status.audience.clone()
        };
        cache.known = true;
        Ok(status)
    }

    pub async fn enroll(
        &self,
        token: &str,
        name: &str,
        sources: &[String],
    ) -> Result<String, String> {
        let payload = serde_json::json!({
            "token": token, "name": name, "publicKey": self.identity.public_key, "sources": sources
        });
        let body = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
        let (data, _) = self
            .do_request(reqwest::Method::POST, "/enroll", &body)
            .await?;
        let resp: serde_json::Value = serde_json::from_slice(&data)
            .map_err(|e| format!("parsing enrollment response: {e}"))?;
        Ok(resp
            .get("fingerprint")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string())
    }

    pub async fn backups(&self) -> Result<Vec<super::store::Backups>, String> {
        let (data, _) = self
            .do_request(reqwest::Method::GET, "/backups", b"")
            .await?;
        #[derive(serde::Deserialize)]
        struct Resp {
            #[serde(default)]
            backups: Vec<super::store::Backups>,
        }
        let resp: Resp =
            serde_json::from_slice(&data).map_err(|e| format!("parsing backups: {e}"))?;
        Ok(resp.backups)
    }

    pub async fn manifest(&self, source: &str, chain: &str) -> Result<Manifest, String> {
        validate_source(source)?;
        let mut path = format!("/manifest/{source}");
        if !chain.is_empty() {
            path.push_str(&format!("?chain={chain}"));
        }
        let (data, _) = self.do_request(reqwest::Method::GET, &path, b"").await?;
        serde_json::from_slice(&data).map_err(|e| format!("parsing manifest: {e}"))
    }

    async fn stored_chunks(
        &self,
        source: &str,
        chain: &str,
    ) -> Result<(HashMap<i64, StoredChunk>, bool), String> {
        validate_source(source)?;
        let path = format!("/chunks/{source}?chain={chain}");
        let (data, _) = self.do_request(reqwest::Method::GET, &path, b"").await?;
        #[derive(serde::Deserialize)]
        struct Entry {
            index: i64,
            #[serde(default)]
            digest: String,
            #[serde(default)]
            generation: u16,
        }
        #[derive(serde::Deserialize)]
        struct Resp {
            #[serde(default)]
            published: bool,
            #[serde(default)]
            chunks: Vec<Entry>,
        }
        let resp: Resp =
            serde_json::from_slice(&data).map_err(|e| format!("parsing chunk list: {e}"))?;
        let mut stored = HashMap::new();
        for e in resp.chunks {
            stored.insert(
                e.index,
                StoredChunk {
                    digest: e.digest,
                    generation: e.generation,
                },
            );
        }
        Ok((stored, resp.published))
    }

    pub async fn chains(&self, source: &str) -> Result<Vec<ChainSummary>, String> {
        validate_source(source)?;
        let (data, _) = self
            .do_request(reqwest::Method::GET, &format!("/chains/{source}"), b"")
            .await?;
        #[derive(serde::Deserialize)]
        struct Resp {
            #[serde(default)]
            chains: Vec<ChainSummary>,
        }
        let resp: Resp =
            serde_json::from_slice(&data).map_err(|e| format!("parsing chain list: {e}"))?;
        Ok(resp.chains)
    }

    async fn sequence(&self, source: &str, chain: &str) -> Result<Vec<ChainSummary>, String> {
        validate_source(source)?;
        let mut path = format!("/sequence/{source}");
        if !chain.is_empty() {
            path.push_str(&format!("?chain={chain}"));
        }
        let (data, _) = self.do_request(reqwest::Method::GET, &path, b"").await?;
        #[derive(serde::Deserialize)]
        struct Resp {
            #[serde(default)]
            chains: Vec<ChainSummary>,
        }
        let resp: Resp = serde_json::from_slice(&data)
            .map_err(|e| format!("parsing the restore sequence: {e}"))?;
        if resp.chains.is_empty() {
            return Err(format!("no backup of {source} is stored here"));
        }
        Ok(resp.chains)
    }

    /// The chains needed to rebuild a source from scratch, oldest first.
    pub async fn restore_sequence(
        &self,
        source: &str,
        chain: &str,
    ) -> Result<Vec<ChainSummary>, String> {
        let last = self.last_published_sequence(source)?;
        if let Ok(seq) = self.sequence(source, chain).await {
            if !chain.is_empty() && seq.last().map(|c| c.chain.as_str()) != Some(chain) {
                return Err(format!(
                    "refusing to restore: the receiver returned chain {:?} instead of the requested chain {chain} for {source}",
                    seq.last().map(|c| c.chain.as_str()).unwrap_or("")
                ));
            }
            // An explicitly selected older chain is allowed only when the
            // receiver is honest: the unsigned /chains listing must advertise a
            // chain at or above the local publish sequence AND that entry must
            // be backed by a validly signed manifest. A hostile receiver can
            // fabricate a synthetic /chains entry, so the listing alone is not
            // trusted (B-13).
            let receiver_honest = if last > 0
                && !chain.is_empty()
                && seq.last().map(|c| c.sequence).unwrap_or(0) < last
            {
                let receiver_chains = self.chains(source).await?;
                self.receiver_has_signed_chain_at_or_above(source, &receiver_chains, last)
                    .await
            } else {
                false
            };
            validate_restore_sequence_with_policy(
                source,
                &seq,
                last,
                chain.is_empty(),
                receiver_honest,
            )?;
            return Ok(seq);
        }
        let chains = self.chains(source).await?;
        if chains.is_empty() {
            return Err(format!("no backup of {source} is stored here"));
        }
        if !chain.is_empty() && !chains.iter().any(|c| c.chain == chain) {
            return Err(format!("chain {chain} is not stored for {source}"));
        }
        let target = (!chain.is_empty()).then_some(chain);
        let sequence = build_restore_sequence(&chains, target).map_err(|e| {
            // Keep the historical messages (they name the source) on the
            // receiver-listing fallback path.
            match e.strip_prefix("the chain history contains a loop at ") {
                Some(chain) => format!("the chain history of {source} contains a loop at {chain}"),
                None => e,
            }
        })?;
        let receiver_honest = if last > 0
            && !chain.is_empty()
            && sequence.last().map(|c| c.sequence).unwrap_or(0) < last
        {
            self.receiver_has_signed_chain_at_or_above(source, &chains, last)
                .await
        } else {
            false
        };
        validate_restore_sequence_with_policy(
            source,
            &sequence,
            last,
            chain.is_empty(),
            receiver_honest,
        )?;
        Ok(sequence)
    }

    /// Prove the receiver still holds a newer chain than an explicitly
    /// requested older one without trusting the unsigned `/chains` listing:
    /// for each advertised chain at/above `last_published`, fetch its manifest
    /// and require a valid Ed25519 signature over the sender's key with matching
    /// source, chain and sequence.
    async fn receiver_has_signed_chain_at_or_above(
        &self,
        source: &str,
        chains: &[ChainSummary],
        last_published: u64,
    ) -> bool {
        let mut candidates: Vec<&ChainSummary> = chains
            .iter()
            .filter(|chain| chain.sequence >= last_published)
            .collect();
        candidates.sort_by_key(|chain| std::cmp::Reverse(chain.sequence));
        for candidate in candidates {
            let Ok(manifest) = self.manifest(source, &candidate.chain).await else {
                continue;
            };
            if manifest.version != ENVELOPE_VERSION
                || manifest.source != source
                || manifest.chain != candidate.chain
                || manifest.sequence < last_published
            {
                continue;
            }
            if manifest.verify_signature(&self.identity.public_key).is_ok() {
                return true;
            }
        }
        false
    }

    pub async fn prune(&self, source: &str, keep: usize) -> Result<usize, String> {
        validate_source(source)?;
        let body =
            serde_json::to_vec(&serde_json::json!({ "keep": keep })).map_err(|e| e.to_string())?;
        let (data, _) = self
            .do_request(reqwest::Method::POST, &format!("/prune/{source}"), &body)
            .await?;
        let resp: serde_json::Value =
            serde_json::from_slice(&data).map_err(|e| format!("parsing prune response: {e}"))?;
        Ok(resp
            .get("removedChains")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize)
    }

    /// Stream the plaintext, seal chunk by chunk, upload what is missing and
    /// publish a signed manifest.
    pub async fn push(&self, opts: PushOptions<'_>) -> (PushResult, Option<String>) {
        push_with(self, &self.identity, opts, &PushPolicy::buddy()).await
    }

    /// Pull the stored chunks back, decrypt them and write the original stream.
    pub async fn restore(&self, opts: RestoreOptions<'_>) -> (RestoreResult, Option<String>) {
        restore_chain(self, &self.identity, opts, &RestorePolicy::buddy()).await
    }
}

impl SequenceAnchor for Client {
    fn last_published_sequence(&self, source: &str) -> Result<u64, String> {
        Client::last_published_sequence(self, source)
    }

    fn record_published_sequence(&self, source: &str, sequence: u64) -> Result<(), String> {
        Client::record_published_sequence(self, source, sequence)
    }
}

/// The Buddy HTTP receiver as a chunk store: `GET /chunks/{source}?chain=`,
/// `PUT /chunks/{source}?chain=&index=`, `PUT /manifest/{source}`,
/// `POST /prune/{source}`.
impl ChunkStore for Client {
    async fn stored_chunks(
        &self,
        source: &str,
        chain: &str,
    ) -> Result<(HashMap<i64, StoredChunk>, bool), String> {
        Client::stored_chunks(self, source, chain).await
    }

    async fn put_chunk(
        &self,
        source: &str,
        chain: &str,
        index: i64,
        sealed: &[u8],
    ) -> Result<(), String> {
        let path = format!("/chunks/{source}?chain={chain}&index={index}");
        self.do_request(reqwest::Method::PUT, &path, sealed)
            .await
            .map(|_| ())
    }

    async fn publish_manifest(
        &self,
        source: &str,
        _manifest: &Manifest,
        payload: &[u8],
    ) -> Result<(), String> {
        self.do_request(
            reqwest::Method::PUT,
            &format!("/manifest/{source}"),
            payload,
        )
        .await
        .map(|_| ())
    }

    async fn prune(&self, source: &str, keep: usize) -> Result<usize, String> {
        Client::prune(self, source, keep).await
    }
}

/// The Buddy HTTP receiver as a chunk source: `GET /manifest/{source}[?chain=]`
/// and `GET /chunks/{source}?chain=&index=`.
impl ChunkSource for Client {
    async fn fetch_manifest(&self, source: &str, chain: &str) -> Result<Manifest, String> {
        self.manifest(source, chain).await
    }

    async fn fetch_chunk(&self, source: &str, chain: &str, index: i64) -> Result<Vec<u8>, String> {
        let path = format!("/chunks/{source}?chain={chain}&index={index}");
        self.do_request(reqwest::Method::GET, &path, b"")
            .await
            .map(|(data, _)| data)
    }
}

fn describe_error(status: u16, data: &[u8]) -> String {
    if let Ok(payload) = serde_json::from_slice::<serde_json::Value>(data) {
        if let Some(err) = payload.get("error").and_then(|v| v.as_str()) {
            if !err.is_empty() {
                return format!("{err} ({status})");
            }
        }
    }
    let text = String::from_utf8_lossy(data).trim().to_string();
    let text = if text.is_empty() {
        "<no body>".to_string()
    } else {
        text
    };
    let text = {
        let mut chars = text.chars();
        let head: String = chars.by_ref().take(300).collect();
        if chars.next().is_some() {
            format!("{head}...")
        } else {
            head
        }
    };
    format!("{text} ({status})")
}

#[cfg(test)]
mod tests {
    use super::{describe_error, validate_restore_sequence, ChainSummary};
    use base64::Engine;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn chain(name: &str, from: &str, to: &str, sequence: u64) -> ChainSummary {
        ChainSummary {
            chain: name.to_string(),
            from_guid: from.to_string(),
            to_guid: to.to_string(),
            sequence,
            ..Default::default()
        }
    }

    #[test]
    fn contiguous_sequence_is_accepted() {
        let seq = vec![
            chain("a", "", "g1", 1),
            chain("b", "g1", "g2", 2),
            chain("c", "g2", "g3", 3),
        ];
        assert!(validate_restore_sequence("naslos-test/data", &seq, 3).is_ok());
        assert!(validate_restore_sequence("naslos-test/data", &seq, 2).is_ok());
    }

    #[test]
    fn missing_base_is_refused() {
        let seq = vec![chain("b", "g1", "g2", 2)];
        assert!(validate_restore_sequence("s", &seq, 0).is_err());
    }

    #[test]
    fn a_gap_is_refused() {
        let seq = vec![chain("a", "", "g1", 1), chain("c", "g2", "g3", 3)];
        assert!(validate_restore_sequence("s", &seq, 0).is_err());
    }

    #[test]
    fn out_of_order_sequences_are_refused() {
        let seq = vec![chain("a", "", "g1", 2), chain("b", "g1", "g2", 1)];
        assert!(validate_restore_sequence("s", &seq, 0).is_err());
    }

    #[test]
    fn a_stale_sequence_is_refused() {
        let seq = vec![chain("a", "", "g1", 1)];
        assert!(validate_restore_sequence("s", &seq, 5).is_err());
    }

    #[test]
    fn a_repeated_chain_is_refused() {
        let seq = vec![chain("a", "", "g1", 1), chain("a", "g1", "g2", 2)];
        assert!(validate_restore_sequence("s", &seq, 0).is_err());
    }

    #[test]
    fn describe_error_prefers_the_json_error_field() {
        assert_eq!(describe_error(500, br#"{"error":"boom"}"#), "boom (500)");
    }

    #[test]
    fn describe_error_falls_back_to_the_raw_body_for_an_empty_error() {
        let message = describe_error(400, br#"{"error":""}"#);
        assert!(message.ends_with(" (400)"), "{message}");
        assert!(message.contains("error"), "{message}");
    }

    #[test]
    fn describe_error_trims_a_plain_text_body() {
        assert_eq!(describe_error(418, b"  nope  "), "nope (418)");
    }

    #[test]
    fn describe_error_reports_an_empty_body() {
        assert_eq!(describe_error(502, b""), "<no body> (502)");
    }

    #[test]
    fn describe_error_truncates_a_long_body() {
        let body = "a".repeat(350);
        let message = describe_error(500, body.as_bytes());
        assert!(
            message.starts_with(&format!("{}...", "a".repeat(300))),
            "{message}"
        );
        assert!(message.ends_with(" (500)"), "{message}");
    }

    #[test]
    fn describe_error_lossily_decodes_non_utf8_bytes() {
        let message = describe_error(500, &[0xff, 0xfe]);
        assert!(message.ends_with(" (500)"), "{message}");
        assert_eq!(message, "\u{FFFD}\u{FFFD} (500)");
    }

    /// A minimal HTTP/1.1 stub for the sender client tests. One request per
    /// connection, `Connection: close`, JSON content type.
    async fn http_stub<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
    where
        F: Fn(&str, &str) -> (u16, &'static str, Vec<u8>) + Send + Sync + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the test receiver");
        let addr = listener.local_addr().expect("local address");
        let handler = Arc::new(handler);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let handler = handler.clone();
                tokio::spawn(async move {
                    use tokio::io::AsyncWriteExt;
                    let Some((method, path)) = read_http_request(&mut socket).await else {
                        return;
                    };
                    let (status, reason, body) = handler(&method, &path);
                    let head = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                });
            }
        });
        (format!("http://{addr}"), handle)
    }

    async fn read_http_request(socket: &mut tokio::net::TcpStream) -> Option<(String, String)> {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        let header_end = loop {
            let mut chunk = [0u8; 1024];
            let n = socket.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            if buf.len() > 64 * 1024 {
                return None;
            }
        };
        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let mut lines = head.lines();
        let mut first = lines.next()?.split_whitespace();
        let method = first.next()?.to_string();
        let path = first.next()?.to_string();
        let content_length = lines
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                if name.eq_ignore_ascii_case("content-length") {
                    value.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        let mut remaining = content_length.saturating_sub(buf.len().saturating_sub(header_end));
        while remaining > 0 {
            let mut chunk = [0u8; 8192];
            let n = socket.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            remaining = remaining.saturating_sub(n);
        }
        Some((method, path))
    }

    fn test_identity() -> Arc<super::Identity> {
        Arc::new(
            super::super::keys::new_identity("sender").expect("generate the test sender identity"),
        )
    }

    fn options<'a>(
        out: &'a mut (dyn tokio::io::AsyncWrite + Unpin + Send),
        expected: &'a ChainSummary,
    ) -> super::RestoreOptions<'a> {
        super::RestoreOptions {
            source: "naslos-test/data",
            chain: &expected.chain,
            out,
            progress: None,
            skip_signature_check: false,
            expected_sequence: Some(expected.sequence),
            expected_from_guid: &expected.from_guid,
            expected_to_guid: &expected.to_guid,
            expected_kind: &expected.kind,
            expected_from_snapshot: &expected.from_snapshot,
            expected_to_snapshot: &expected.to_snapshot,
        }
    }

    /// A receiving side that answers every request with a redirect. A 302 is
    /// not an acknowledgement: push must fail and must not publish a manifest
    /// or drop the resume state.
    #[tokio::test]
    async fn a_redirecting_receiver_fails_the_push_and_keeps_the_resume_state() {
        let (base, server) = http_stub(|method, path| {
            if path.starts_with("/api/buddy/v1/status") {
                (200, "OK", b"{}".to_vec())
            } else if method == "GET" && path.starts_with("/api/buddy/v1/chunks/") {
                (200, "OK", br#"{"published":false,"chunks":[]}"#.to_vec())
            } else if method == "PUT" && path.starts_with("/api/buddy/v1/chunks/") {
                (200, "OK", b"{}".to_vec())
            } else if method == "PUT" && path.starts_with("/api/buddy/v1/manifest/") {
                (302, "Found", Vec::new())
            } else {
                (404, "Not Found", b"{}".to_vec())
            }
        })
        .await;

        let dir = tempfile::tempdir().expect("tempdir");
        let state_path = dir.path().join("buddy-state.json");
        let state_shown = state_path.display().to_string();
        let state = super::ChainState::new("naslos-test/data", "raw").expect("chain state");
        state.save(&state_shown).expect("persist the resume state");

        let client = super::Client::new(&base, test_identity());
        let mut reader: &[u8] = b"hello";
        let (result, error) = client
            .push(super::PushOptions {
                source: "naslos-test/data",
                kind: "raw",
                reader: &mut reader,
                state: Some(state.clone()),
                from_snapshot: "",
                to_snapshot: "",
                from_guid: "",
                to_guid: "",
                prune_keep: 1,
                progress: None,
                before_publish: None,
                save_state: &|s| s.save(&state_shown),
            })
            .await;

        server.abort();
        let error = error.expect("a 302 must not be reported as a successful backup");
        assert!(error.contains("302"), "{error}");
        assert!(
            result.manifest.is_none(),
            "a manifest must not be published from a redirect"
        );
        let resumed = super::ChainState::load(&state_shown)
            .expect("the resume state must survive a failed publish");
        assert_eq!(resumed.chain, result.chain);
        assert!(
            resumed.generation >= 1,
            "the persisted generation must not be reused"
        );
    }

    fn signed_manifest(identity: &super::Identity, sequence: u64) -> (super::Manifest, Vec<u8>) {
        let kek = identity.kek_bytes().expect("identity KEK");
        let dek = super::super::envelope::generate_dek().expect("data key");
        let prefix = super::new_stream_prefix().expect("stream prefix");
        let mut manifest = super::Manifest {
            version: super::super::envelope::ENVELOPE_VERSION,
            source: "naslos-test/data".to_string(),
            chain: "abcd".to_string(),
            kind: "tar".to_string(),
            from_snapshot: "snap-a".to_string(),
            to_snapshot: "snap-b".to_string(),
            from_guid: "guid-a".to_string(),
            to_guid: "guid-b".to_string(),
            created_at: chrono::Utc::now(),
            key_id: String::new(),
            sequence,
            generation: 1,
            stream_prefix: base64::engine::general_purpose::STANDARD.encode(prefix),
            chunk_plain_size: super::super::envelope::CHUNK_PLAIN_SIZE as i64,
            chunks: Vec::new(),
            dek_wrapped: super::super::envelope::wrap_dek(&kek, &dek, "naslos-test/data", "abcd")
                .expect("wrap the data key"),
            signature: String::new(),
        };
        manifest.sign(identity).expect("sign the test manifest");
        let body = serde_json::to_vec(&manifest).expect("serialize the test manifest");
        (manifest, body)
    }

    fn signed_chain_manifest_body(
        identity: &super::Identity,
        source: &str,
        chain: &str,
        sequence: u64,
    ) -> Vec<u8> {
        let (mut manifest, _) = signed_manifest(identity, sequence);
        manifest.source = source.to_string();
        manifest.chain = chain.to_string();
        manifest.sign(identity).expect("sign the test manifest");
        serde_json::to_vec(&manifest).expect("serialize the test manifest")
    }

    /// A manifest that disagrees with the unsigned chain summary must be
    /// refused before any chunk is fetched (and so before any plaintext is
    /// produced).
    #[tokio::test]
    async fn a_manifest_that_disagrees_with_the_summary_is_refused_before_chunks() {
        let identity = test_identity();
        let (_, manifest_body) = signed_manifest(&identity, 1);
        let chunk_requests = Arc::new(AtomicUsize::new(0));
        let counter = chunk_requests.clone();
        let (base, server) = http_stub(move |_method, path| {
            if path.starts_with("/api/buddy/v1/status") {
                (200, "OK", b"{}".to_vec())
            } else if path.starts_with("/api/buddy/v1/manifest/") {
                (200, "OK", manifest_body.clone())
            } else if path.starts_with("/api/buddy/v1/chunks/") {
                counter.fetch_add(1, Ordering::Relaxed);
                (404, "Not Found", b"{}".to_vec())
            } else {
                (404, "Not Found", b"{}".to_vec())
            }
        })
        .await;

        let client = super::Client::new(&base, identity);
        type Corrupt = fn(&mut ChainSummary);
        let mismatches: [(&str, Corrupt); 5] = [
            ("fromGUID", |c| c.from_guid = "other-a".into()),
            ("toGUID", |c| c.to_guid = "other-b".into()),
            ("kind", |c| c.kind = "zfs-send".into()),
            ("fromSnapshot", |c| c.from_snapshot = "other-a".into()),
            ("toSnapshot", |c| c.to_snapshot = "other-b".into()),
        ];
        for (field, corrupt) in mismatches {
            let mut summary = ChainSummary {
                chain: "abcd".to_string(),
                kind: "tar".to_string(),
                from_snapshot: "snap-a".to_string(),
                to_snapshot: "snap-b".to_string(),
                from_guid: "guid-a".to_string(),
                to_guid: "guid-b".to_string(),
                sequence: 1,
                ..Default::default()
            };
            corrupt(&mut summary);
            let mut sink = tokio::io::sink();
            let (_, error) = client.restore(options(&mut sink, &summary)).await;
            let error = error.unwrap_or_else(|| panic!("{field} mismatch must be refused"));
            assert!(error.contains(field), "{field}: {error}");
        }
        server.abort();
        assert_eq!(
            chunk_requests.load(Ordering::Relaxed),
            0,
            "no chunk may be fetched for a manifest that disagrees with the summary"
        );
    }

    const HONEST_CHAINS: &[u8] = br#"{"chains":[{"chain":"new","kind":"tar","fromGUID":"g1","toGUID":"g2","fromSnapshot":"","toSnapshot":"s2","sequence":2},{"chain":"old","kind":"tar","fromGUID":"","toGUID":"g1","fromSnapshot":"","toSnapshot":"s1","sequence":1}]}"#;
    const OLD_SEQUENCE: &[u8] = br#"{"chains":[{"chain":"old","kind":"tar","fromGUID":"","toGUID":"g1","fromSnapshot":"","toSnapshot":"s1","sequence":1}]}"#;

    /// An honest receiver holding [seq 1, seq 2] lets the caller restore the
    /// explicitly selected older chain; an automatic restore takes the newest
    /// chain and an automatic restore from a withholding receiver is rejected.
    #[tokio::test]
    async fn explicit_chain_restore_allows_an_older_chain_only_from_an_honest_receiver() {
        let identity = test_identity();
        let chain_body = HONEST_CHAINS.to_vec();
        let new_manifest = signed_chain_manifest_body(&identity, "naslos-test/data", "new", 2);
        let (base, server) = http_stub(move |_method, path| {
            if path.starts_with("/api/buddy/v1/sequence/") {
                (200, "OK", OLD_SEQUENCE.to_vec())
            } else if path.starts_with("/api/buddy/v1/chains/") {
                (200, "OK", chain_body.clone())
            } else if path.starts_with("/api/buddy/v1/manifest/") {
                (200, "OK", new_manifest.clone())
            } else {
                (404, "Not Found", b"{}".to_vec())
            }
        })
        .await;
        let mut client = super::Client::new(&base, identity);
        let anchor_dir = tempfile::tempdir().expect("tempdir");
        client.sequence_dir = anchor_dir.path().display().to_string();
        client
            .record_published_sequence("naslos-test/data", 2)
            .expect("record the local publish anchor");

        let explicit = client
            .restore_sequence("naslos-test/data", "old")
            .await
            .expect("an honest receiver allows an explicitly selected older chain");
        assert_eq!(explicit.len(), 1);
        assert_eq!(explicit[0].chain, "old");
        assert_eq!(explicit[0].sequence, 1);

        let error = client
            .restore_sequence("naslos-test/data", "")
            .await
            .expect_err("an automatic restore must still reject the stale /sequence reply");
        assert!(error.contains("refusing to restore"), "{error}");
        assert!(error.contains("published 2"), "{error}");
        server.abort();
    }

    #[tokio::test]
    async fn a_withholding_receiver_is_rejected_even_for_an_explicit_chain() {
        let (base, server) = http_stub(move |_method, path| {
            if path.starts_with("/api/buddy/v1/sequence/") {
                (200, "OK", OLD_SEQUENCE.to_vec())
            } else if path.starts_with("/api/buddy/v1/chains/") {
                // The receiver hides the newer chain it should still hold.
                (200, "OK", OLD_SEQUENCE.to_vec())
            } else {
                (404, "Not Found", b"{}".to_vec())
            }
        })
        .await;
        let mut client = super::Client::new(&base, test_identity());
        let anchor_dir = tempfile::tempdir().expect("tempdir");
        client.sequence_dir = anchor_dir.path().display().to_string();
        client
            .record_published_sequence("naslos-test/data", 2)
            .expect("record the local publish anchor");

        let error = client
            .restore_sequence("naslos-test/data", "old")
            .await
            .expect_err("a hostile/withholding receiver must be rejected");
        assert!(error.contains("refusing to restore"), "{error}");
        assert!(error.contains("published 2"), "{error}");
        assert!(error.contains("withholding"), "{error}");
        server.abort();
    }

    #[tokio::test]
    async fn a_sequence_ending_in_a_different_chain_is_rejected() {
        let wrong_chain = br#"{"chains":[{"chain":"other","kind":"tar","fromGUID":"","toGUID":"g1","fromSnapshot":"","toSnapshot":"s1","sequence":1}]}"#.to_vec();
        let (base, server) = http_stub(move |_method, path| {
            if path.starts_with("/api/buddy/v1/sequence/") {
                (200, "OK", wrong_chain.clone())
            } else {
                (404, "Not Found", b"{}".to_vec())
            }
        })
        .await;
        let mut client = super::Client::new(&base, test_identity());
        let anchor_dir = tempfile::tempdir().expect("tempdir");
        client.sequence_dir = anchor_dir.path().display().to_string();
        client
            .record_published_sequence("naslos-test/data", 2)
            .expect("record the local publish anchor");

        let error = client
            .restore_sequence("naslos-test/data", "old")
            .await
            .expect_err("a receiver that ignores the requested chain must be rejected");
        assert!(error.contains("requested chain old"), "{error}");
        assert!(error.contains("other"), "{error}");
        server.abort();
    }

    /// The receiver-listing fallback path applies the same explicit-chain rule.
    #[tokio::test]
    async fn explicit_chain_fallback_bypasses_the_publish_anchor() {
        let identity = test_identity();
        let chain_body = HONEST_CHAINS.to_vec();
        let new_manifest = signed_chain_manifest_body(&identity, "naslos-test/data", "new", 2);
        let (base, server) = http_stub(move |_method, path| {
            if path.starts_with("/api/buddy/v1/chains/") {
                (200, "OK", chain_body.clone())
            } else if path.starts_with("/api/buddy/v1/manifest/") {
                (200, "OK", new_manifest.clone())
            } else {
                (404, "Not Found", b"{}".to_vec())
            }
        })
        .await;
        let mut client = super::Client::new(&base, identity);
        let anchor_dir = tempfile::tempdir().expect("tempdir");
        client.sequence_dir = anchor_dir.path().display().to_string();
        client
            .record_published_sequence("naslos-test/data", 2)
            .expect("record the local publish anchor");

        let explicit = client
            .restore_sequence("naslos-test/data", "old")
            .await
            .expect("the fallback path must restore an explicitly selected older chain");
        assert_eq!(explicit[0].chain, "old");
        let automatic = client
            .restore_sequence("naslos-test/data", "")
            .await
            .expect("an automatic restore from an honest receiver takes the newest chain");
        assert_eq!(automatic.last().map(|c| c.chain.as_str()), Some("new"));
        server.abort();
    }

    #[tokio::test]
    async fn explicit_chain_fallback_rejects_a_withholding_receiver() {
        let chain_body = OLD_SEQUENCE.to_vec();
        let (base, server) = http_stub(move |_method, path| {
            if path.starts_with("/api/buddy/v1/chains/") {
                (200, "OK", chain_body.clone())
            } else {
                (404, "Not Found", b"{}".to_vec())
            }
        })
        .await;
        let mut client = super::Client::new(&base, test_identity());
        let anchor_dir = tempfile::tempdir().expect("tempdir");
        client.sequence_dir = anchor_dir.path().display().to_string();
        client
            .record_published_sequence("naslos-test/data", 2)
            .expect("record the local publish anchor");

        let error = client
            .restore_sequence("naslos-test/data", "old")
            .await
            .expect_err("the fallback list must also reveal a withholding receiver");
        assert!(error.contains("refusing to restore"), "{error}");
        assert!(error.contains("published 2"), "{error}");
        assert!(error.contains("withholding"), "{error}");
        server.abort();
    }

    #[tokio::test]
    async fn a_forged_unsigned_chain_listing_is_rejected_as_withholding() {
        let identity = test_identity();
        let attacker = Arc::new(
            super::super::keys::new_identity("attacker").expect("generate the attacker identity"),
        );
        let (mut forged, _) = signed_manifest(&attacker, 2);
        forged.source = "naslos-test/data".to_string();
        forged.chain = "new".to_string();
        forged.sign(&attacker).expect("sign the forged manifest");
        let forged_body = serde_json::to_vec(&forged).expect("serialize the forged manifest");
        let (mut unsigned, _) = signed_manifest(&identity, 2);
        unsigned.source = "naslos-test/data".to_string();
        unsigned.chain = "new".to_string();
        unsigned.signature.clear();
        let unsigned_body = serde_json::to_vec(&unsigned).expect("serialize the unsigned manifest");

        for manifest_body in [forged_body, unsigned_body] {
            let chain_body = HONEST_CHAINS.to_vec();
            let (base, server) = http_stub(move |_method, path| {
                if path.starts_with("/api/buddy/v1/sequence/") {
                    (200, "OK", OLD_SEQUENCE.to_vec())
                } else if path.starts_with("/api/buddy/v1/chains/") {
                    (200, "OK", chain_body.clone())
                } else if path.starts_with("/api/buddy/v1/manifest/") {
                    (200, "OK", manifest_body.clone())
                } else {
                    (404, "Not Found", b"{}".to_vec())
                }
            })
            .await;
            let mut client = super::Client::new(&base, identity.clone());
            let anchor_dir = tempfile::tempdir().expect("tempdir");
            client.sequence_dir = anchor_dir.path().display().to_string();
            client
                .record_published_sequence("naslos-test/data", 2)
                .expect("record the local publish anchor");

            let error = client
                .restore_sequence("naslos-test/data", "old")
                .await
                .expect_err(
                    "a synthetic /chains entry without a validly signed manifest must be rejected",
                );
            assert!(error.contains("refusing to restore"), "{error}");
            assert!(error.contains("withholding"), "{error}");
            server.abort();
        }
    }

    /// The default restore path (no `--chain`) must keep the restore chain
    /// empty so the local publish anchor still refuses a replayed older signed
    /// chain; the summary cross-check fields alone are not a freshness check.
    #[tokio::test]
    async fn a_default_restore_refuses_a_replayed_older_chain_against_the_local_anchor() {
        let identity = test_identity();
        let (manifest, body) = signed_manifest(&identity, 1);
        let chunk_requests = Arc::new(AtomicUsize::new(0));
        let counter = chunk_requests.clone();
        let (base, server) = http_stub(move |_method, path| {
            if path.starts_with("/api/buddy/v1/status") {
                (200, "OK", b"{}".to_vec())
            } else if path.starts_with("/api/buddy/v1/manifest/") {
                (200, "OK", body.clone())
            } else if path.starts_with("/api/buddy/v1/chunks/") {
                counter.fetch_add(1, Ordering::Relaxed);
                (404, "Not Found", b"{}".to_vec())
            } else {
                (404, "Not Found", b"{}".to_vec())
            }
        })
        .await;

        let mut client = super::Client::new(&base, identity);
        let anchor_dir = tempfile::tempdir().expect("tempdir");
        client.sequence_dir = anchor_dir.path().display().to_string();
        client
            .record_published_sequence("naslos-test/data", 2)
            .expect("record the local publish anchor");

        let mut sink = tokio::io::sink();
        let summary = ChainSummary {
            chain: manifest.chain.clone(),
            kind: manifest.kind.clone(),
            from_snapshot: manifest.from_snapshot.clone(),
            to_snapshot: manifest.to_snapshot.clone(),
            from_guid: manifest.from_guid.clone(),
            to_guid: manifest.to_guid.clone(),
            sequence: manifest.sequence,
            ..Default::default()
        };
        let (_, error) = client
            .restore(super::RestoreOptions {
                source: "naslos-test/data",
                chain: "",
                out: &mut sink,
                progress: None,
                skip_signature_check: false,
                expected_sequence: None,
                expected_from_guid: &summary.from_guid,
                expected_to_guid: &summary.to_guid,
                expected_kind: &summary.kind,
                expected_from_snapshot: &summary.from_snapshot,
                expected_to_snapshot: &summary.to_snapshot,
            })
            .await;
        server.abort();
        let error = error.expect("a replayed older chain must be refused by the local anchor");
        assert!(error.contains("stale manifest"), "{error}");
        assert_eq!(
            chunk_requests.load(Ordering::Relaxed),
            0,
            "no chunk may be fetched for a replayed chain"
        );
    }
}
