//! Buddy peers (port of `api/internal/buddy/peers.go`): the senders authorized
//! to push to this instance, and the source/quota validation around them.

use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::Mutex;

use super::envelope::MAX_SEALED_CHUNK_SIZE;
use super::keys::public_key_of;

/// The smallest useful quota: one sealed chunk.
pub const MIN_PEER_QUOTA: i64 = MAX_SEALED_CHUNK_SIZE as i64;
/// The largest quota (so a fat-fingered value cannot look like "unlimited").
pub const MAX_PEER_QUOTA: i64 = 1i64 << 60;

/// The shape of a logical backup source (`naslos-a/tank/data`).
pub fn validate_source(source: &str) -> Result<(), String> {
    if source.trim().is_empty() {
        return Err("source is required".to_string());
    }
    if source.len() > 200 {
        return Err("source must be 200 characters or fewer".to_string());
    }
    if source.contains("..") || source.starts_with('/') {
        return Err(format!(
            "invalid source {source:?}: it must be a relative logical name"
        ));
    }
    // Every path segment must begin with a lowercase letter or digit: a
    // segment like `.hidden` would make the source's bytes invisible to the
    // usage scan (the same quota bypass the chain-id rule closes).
    for segment in source.split('/') {
        let mut chars = segment.chars();
        match chars.next() {
            Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit() => {}
            _ => return Err(invalid_source(source)),
        }
        if !chars
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
        {
            return Err(invalid_source(source));
        }
    }
    Ok(())
}

fn invalid_source(source: &str) -> String {
    format!("invalid source {source:?}: use lowercase letters, digits, '.', '_', '-' or '/'")
}

/// Validate a peer's quota: 0 means unlimited.
pub fn validate_quota(quota: i64) -> Result<(), String> {
    if quota < 0 {
        return Err("quota must not be negative (0 means unlimited)".to_string());
    }
    if quota == 0 {
        return Ok(());
    }
    if quota < MIN_PEER_QUOTA {
        return Err(format!(
            "quota must be at least {MIN_PEER_QUOTA} bytes (one chunk), or 0 for unlimited"
        ));
    }
    if quota > MAX_PEER_QUOTA {
        return Err(format!(
            "quota {quota} is implausibly large (maximum {MAX_PEER_QUOTA})"
        ));
    }
    Ok(())
}

/// A sender authorized to push to this instance.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Peer {
    pub name: String,
    #[serde(rename = "publicKey")]
    pub public_key: String,
    #[serde(default)]
    pub fingerprint: String,
    #[serde(
        rename = "allowedSources",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub allowed_sources: Vec<String>,
    #[serde(rename = "quotaBytes", default, skip_serializing_if = "is_zero")]
    pub quota_bytes: i64,
    pub enabled: bool,
    #[serde(rename = "createdAt", default)]
    pub created_at: Option<DateTime<Utc>>,
    #[serde(
        rename = "lastSeenAt",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub last_seen_at: Option<DateTime<Utc>>,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

impl Peer {
    /// Whether the peer may write the given source.
    pub fn allows(&self, source: &str) -> bool {
        if self.allowed_sources.is_empty() {
            return true;
        }
        for allowed in &self.allowed_sources {
            let allowed = allowed.trim();
            if allowed.is_empty() {
                continue;
            }
            let prefix = format!("{}/", allowed.trim_end_matches('/'));
            if source == allowed || source.starts_with(&prefix) {
                return true;
            }
        }
        false
    }
}

/// Why a revoke failed. The API maps an I/O failure to 500 (the peer is still
/// authorized) instead of pretending it was unknown (B-3).
#[derive(Debug, thiserror::Error)]
pub enum PeerRemoveError {
    #[error("peer {0:?} not found")]
    NotFound(String),
    #[error("{0}")]
    Save(String),
}

/// Why adding/updating a peer failed. A corrupt or unreadable registry is a
/// server-side failure (500), not a bad request from the caller.
#[derive(Debug, thiserror::Error)]
pub enum PeerAddError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Load(String),
    #[error("{0}")]
    Save(String),
}

/// The peer registry, persisted as JSON. Mutations are persist-then-swap: a
/// failed save leaves the in-memory registry identical to the file, so a
/// revoke cannot look applied only until the next restart (B-3).
pub struct PeerStore {
    path: String,
    peers: Mutex<HashMap<String, Peer>>,
    /// Set when the persisted registry could not be read or parsed. Mutations
    /// are refused and the file is preserved (plus a 0600 `.corrupt-*` copy),
    /// so a corrupt registry can never be replaced by an empty peer list on the
    /// next add/remove (B-16).
    load_error: Mutex<Option<String>>,
}

impl PeerStore {
    pub fn new(path: &str) -> Self {
        let store = Self {
            path: path.to_string(),
            peers: Mutex::new(HashMap::new()),
            load_error: Mutex::new(None),
        };
        store.reload();
        store
    }

    pub fn store_path(&self) -> &str {
        &self.path
    }

    /// Reload the registry from disk. A missing file is an empty registry; an
    /// unreadable or corrupt file sets `load_error` and fails closed.
    fn reload(&self) {
        let mut guard = self.peers.lock().unwrap();
        guard.clear();
        *self.load_error.lock().unwrap() = None;
        if self.path.is_empty() {
            return;
        }
        let data = match std::fs::read(&self.path) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => {
                let message = format!(
                    "the peer registry {} could not be read: {e}; refusing to change Buddy peers",
                    self.path
                );
                tracing::error!("{message}");
                *self.load_error.lock().unwrap() = Some(message);
                return;
            }
        };
        let list: Vec<Peer> = match serde_json::from_slice(&data) {
            Ok(list) => list,
            Err(e) => {
                let backup = match backup_corrupt_peers(&self.path, &data) {
                    Ok(path) => format!(" (backup saved to {})", path.display()),
                    Err(backup_err) => format!(" ({backup_err})"),
                };
                let message = format!(
                    "the peer registry {} is corrupt: {e}{backup}; repair it or replace it with a valid store before changing Buddy peers",
                    self.path
                );
                tracing::error!("{message}");
                *self.load_error.lock().unwrap() = Some(message);
                return;
            }
        };
        for mut p in list {
            if p.name.is_empty() || p.public_key.is_empty() {
                continue;
            }
            if p.fingerprint.is_empty() {
                match public_key_of(&p.public_key) {
                    Ok((_, fp)) => p.fingerprint = fp,
                    Err(_) => continue,
                }
            }
            guard.insert(p.name.clone(), p);
        }
    }

    /// Read the registry; a missing file is an empty registry. `new()` already
    /// loaded once, so an existing load error is returned without re-reading
    /// (and without writing a second corrupt-file backup).
    pub fn load(&self) -> Result<(), String> {
        if let Some(error) = self.load_error() {
            return Err(error);
        }
        self.reload();
        match self.load_error() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    pub fn load_error(&self) -> Option<String> {
        self.load_error.lock().unwrap().clone()
    }

    /// Fail closed unless the persisted registry was read successfully.
    pub fn require_loaded(&self) -> Result<(), String> {
        match self.load_error.lock().unwrap().clone() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn save(&self, guard: &HashMap<String, Peer>) -> Result<(), String> {
        if self.path.is_empty() {
            return Ok(());
        }
        let mut list: Vec<&Peer> = guard.values().collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        let mut data =
            serde_json::to_vec_pretty(&list).map_err(|e| format!("encoding peers: {e}"))?;
        data.push(b'\n');
        crate::chartsrepo::write_atomic(&self.path, &data, 0o600, 0o750)
    }

    /// Authorize a peer (enrollment).
    pub fn add(&self, mut p: Peer) -> Result<(), PeerAddError> {
        self.require_loaded().map_err(PeerAddError::Load)?;
        if p.name.trim().is_empty() {
            return Err(PeerAddError::Invalid("peer name is required".to_string()));
        }
        let (_, fingerprint) = public_key_of(&p.public_key).map_err(PeerAddError::Invalid)?;
        validate_quota(p.quota_bytes).map_err(PeerAddError::Invalid)?;
        p.fingerprint = fingerprint;
        if p.created_at.is_none() {
            p.created_at = Some(Utc::now());
        }

        let mut guard = self.peers.lock().unwrap();
        for existing in guard.values() {
            if existing.fingerprint == p.fingerprint && existing.name != p.name {
                return Err(PeerAddError::Invalid(format!(
                    "this key is already authorized as {:?}",
                    existing.name
                )));
            }
            if existing.name == p.name && existing.fingerprint != p.fingerprint {
                return Err(PeerAddError::Invalid(format!(
                    "peer {:?} already exists with a different key; revoke it before authorizing a new key under that name",
                    p.name
                )));
            }
        }
        let mut candidate = guard.clone();
        candidate.insert(p.name.clone(), p);
        self.save(&candidate).map_err(PeerAddError::Save)?;
        *guard = candidate;
        Ok(())
    }

    /// Revoke a peer's access. The revoked registry is written before the
    /// in-memory map is replaced, so a full or read-only state volume reports
    /// the failure and leaves the peer authorized instead of revoking it until
    /// the next restart.
    pub fn remove(&self, name: &str) -> Result<(), PeerRemoveError> {
        self.require_loaded().map_err(PeerRemoveError::Save)?;
        let mut guard = self.peers.lock().unwrap();
        if !guard.contains_key(name) {
            return Err(PeerRemoveError::NotFound(name.to_string()));
        }
        let mut candidate = guard.clone();
        candidate.remove(name);
        self.save(&candidate).map_err(PeerRemoveError::Save)?;
        *guard = candidate;
        Ok(())
    }

    pub fn list(&self) -> Vec<Peer> {
        let guard = self.peers.lock().unwrap();
        let mut out: Vec<Peer> = guard.values().cloned().collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    pub fn get(&self, name: &str) -> Option<Peer> {
        self.peers.lock().unwrap().get(name).cloned()
    }

    pub fn by_fingerprint(&self, fingerprint: &str) -> Option<Peer> {
        self.peers
            .lock()
            .unwrap()
            .values()
            .find(|p| p.fingerprint == fingerprint)
            .cloned()
    }

    pub fn count(&self) -> usize {
        self.peers.lock().unwrap().len()
    }

    /// Record that a peer made a request (best effort).
    pub fn touch_seen(&self, name: &str, t: DateTime<Utc>) {
        let mut guard = self.peers.lock().unwrap();
        if let Some(p) = guard.get_mut(name) {
            p.last_seen_at = Some(t);
            let _ = self.save(&guard);
        }
    }
}

/// Save a 0600 copy of a corrupt registry beside it so the operator can
/// recover it and no later write destroys the only copy.
fn backup_corrupt_peers(path: &str, data: &[u8]) -> Result<PathBuf, String> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    for attempt in 0..100u32 {
        let suffix = if attempt == 0 {
            format!(".corrupt-{stamp}")
        } else {
            format!(".corrupt-{stamp}-{attempt}")
        };
        let backup = PathBuf::from(format!("{path}{suffix}"));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true).mode(0o600);
        let mut file = match options.open(&backup) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "saving corrupt-peer backup {}: {e}",
                    backup.display()
                ))
            }
        };
        if let Err(e) = file.write_all(data).and_then(|_| file.sync_all()) {
            drop(file);
            let _ = std::fs::remove_file(&backup);
            return Err(format!(
                "writing corrupt-peer backup {}: {e}",
                backup.display()
            ));
        }
        return Ok(backup);
    }
    Err("could not find a free filename for the corrupt-peer backup".to_string())
}

#[cfg(test)]
mod tests {
    use super::super::keys::new_identity;
    use super::*;

    #[test]
    fn source_validation() {
        assert!(validate_source("naslos-a/tank/data").is_ok());
        assert!(validate_source("naslos-a/data.v2").is_ok());
        assert!(validate_source("").is_err());
        assert!(validate_source("/abs").is_err());
        assert!(validate_source("a/../b").is_err());
        assert!(validate_source("Upper/Case").is_err());
        // A dot-led segment would be invisible to the usage scan.
        assert!(validate_source("naslos-a/.hidden").is_err());
        assert!(validate_source("naslos-a/./data").is_err());
        assert!(validate_source("a//b").is_err());
    }

    #[test]
    fn a_failed_revoke_save_keeps_the_peer_authorized() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("peers.json");
        let store = PeerStore::new(path.to_str().unwrap());
        let id = new_identity("p").unwrap();
        store
            .add(Peer {
                name: "p".into(),
                public_key: id.public_key.clone(),
                enabled: true,
                ..Default::default()
            })
            .unwrap();
        // A directory at the store path makes the atomic rename fail even when
        // the tests run as root (permission bits would not).
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();

        let err = store.remove("p").unwrap_err();
        assert!(matches!(err, PeerRemoveError::Save(_)), "{err:?}");
        assert!(
            store.get("p").is_some(),
            "a failed revoke must not drop the live entry"
        );
        assert!(store.by_fingerprint(&id.fingerprint().unwrap()).is_some());
        assert!(matches!(
            store.remove("absent").unwrap_err(),
            PeerRemoveError::NotFound(_)
        ));
    }

    #[test]
    fn quota_validation() {
        assert!(validate_quota(0).is_ok());
        assert!(validate_quota(-1).is_err());
        assert!(validate_quota(MIN_PEER_QUOTA).is_ok());
        assert!(validate_quota(MIN_PEER_QUOTA - 1).is_err());
        assert!(validate_quota(MAX_PEER_QUOTA + 1).is_err());
    }

    #[test]
    fn a_corrupt_registry_fails_closed_and_is_preserved() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("buddy-peers.json");
        let corrupt = b"{this is not json";
        std::fs::write(&path, corrupt).unwrap();

        let store = PeerStore::new(path.to_str().unwrap());
        assert!(store.require_loaded().is_err());
        let id = new_identity("p").unwrap();
        let err = store
            .add(Peer {
                name: "p".into(),
                public_key: id.public_key.clone(),
                enabled: true,
                ..Default::default()
            })
            .unwrap_err();
        assert!(matches!(err, PeerAddError::Load(_)), "{err:?}");
        assert!(err.to_string().contains("corrupt"), "{err}");
        assert!(matches!(
            store.remove("p").unwrap_err(),
            PeerRemoveError::Save(_)
        ));
        assert_eq!(
            std::fs::read(&path).unwrap(),
            corrupt,
            "the corrupt registry must not be overwritten"
        );

        let backups: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".corrupt-"))
            .collect();
        assert_eq!(backups.len(), 1, "the corrupt registry is backed up once");
        assert_eq!(std::fs::read(backups[0].path()).unwrap(), corrupt);
        assert_eq!(
            std::fs::metadata(backups[0].path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "the corrupt backup must be mode 0600"
        );

        // An operator repair loads cleanly on restart.
        std::fs::write(&path, b"[]").unwrap();
        let repaired = PeerStore::new(path.to_str().unwrap());
        assert!(repaired.require_loaded().is_ok());
        assert!(repaired.list().is_empty());
    }

    #[test]
    fn allows_prefix_and_exact() {
        let p = Peer {
            allowed_sources: vec!["naslos-a/".into(), "naslos-b/tank".into()],
            ..Default::default()
        };
        assert!(p.allows("naslos-a/media"));
        assert!(p.allows("naslos-b/tank"));
        assert!(!p.allows("naslos-c/x"));
        assert!(Peer::default().allows("anything"));
    }
}
