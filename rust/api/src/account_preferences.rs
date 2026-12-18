//! Per-user interface preferences (FR-EASY-03).
//!
//! The Easy/Advanced choice lives server-side keyed by the caller's uid, so it
//! follows the user across browsers instead of living in local storage. The
//! file is a versioned JSON document written atomically; a user with no stored
//! preference falls back to `setup.defaultMode` from the API-owned node
//! settings. The uid is always the normalized value from the trusted
//! `Remote-User` header, never a request body field.
//!
//! Reads keep working when the file is corrupt or newer than this build (the
//! caller then sees the default mode); writes are refused so a bad file is
//! never silently overwritten, matching the node-settings store.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use crate::node_settings::InterfaceMode;

/// The only preference document schema version this build writes.
pub const SCHEMA_VERSION: u32 = 1;
const DEFAULT_FILE: &str = "/var/lib/naslos/account-preferences.json";

#[derive(Debug, Serialize, Deserialize)]
struct Document {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    users: BTreeMap<String, InterfaceMode>,
}

/// The resolved preference for one caller: the effective mode and whether it
/// came from an explicit personal choice (false means the setup default).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resolved {
    pub mode: InterfaceMode,
    pub explicit: bool,
}

pub struct Preferences {
    path: String,
    inner: Mutex<BTreeMap<String, InterfaceMode>>,
    loaded: AtomicBool,
    load_error: Mutex<Option<String>>,
}

impl Preferences {
    pub fn new(path: &str) -> Self {
        let store = Self {
            path: path.to_string(),
            inner: Mutex::new(BTreeMap::new()),
            loaded: AtomicBool::new(path.is_empty()),
            load_error: Mutex::new(None),
        };
        if !path.is_empty() {
            if let Err(e) = store.load() {
                tracing::warn!("could not load account preferences: {e}");
            }
        }
        store
    }

    pub fn from_env() -> Self {
        Self::new(
            &std::env::var("ACCOUNT_PREFERENCES_PATH").unwrap_or_else(|_| DEFAULT_FILE.to_string()),
        )
    }

    pub fn loaded(&self) -> bool {
        self.loaded.load(Ordering::SeqCst)
    }

    pub fn load_error(&self) -> Option<String> {
        self.load_error.lock().unwrap().clone()
    }

    pub fn require_loaded(&self) -> Result<(), String> {
        if self.loaded() {
            Ok(())
        } else {
            Err(self
                .load_error()
                .unwrap_or_else(|| format!("account preferences {} are unavailable", self.path)))
        }
    }

    /// The caller's stored preference, if they have set one.
    pub fn mode(&self, uid: &str) -> Option<InterfaceMode> {
        let key = crate::identity::normalize_uid(uid);
        self.inner.lock().unwrap().get(&key).copied()
    }

    /// The effective mode: the stored preference, or `default_mode` when the
    /// user has never chosen one.
    pub fn resolved(&self, uid: &str, default_mode: InterfaceMode) -> Resolved {
        match self.mode(uid) {
            Some(mode) => Resolved {
                mode,
                explicit: true,
            },
            None => Resolved {
                mode: default_mode,
                explicit: false,
            },
        }
    }

    /// Set (`Some(mode)`) or clear (`None`, falling back to the setup default)
    /// the caller's preference. A no-op does not rewrite the file.
    pub fn set(&self, uid: &str, mode: Option<InterfaceMode>) -> Result<(), String> {
        self.require_loaded()?;
        let key = crate::identity::normalize_uid(uid);
        if key.is_empty() {
            return Err("a uid is required".to_string());
        }
        let mut current = self.inner.lock().unwrap();
        if current.get(&key).copied() == mode {
            return Ok(());
        }
        let mut candidate = current.clone();
        match mode {
            Some(mode) => {
                candidate.insert(key, mode);
            }
            None => {
                candidate.remove(&key);
            }
        }
        self.save_locked(&candidate)?;
        *current = candidate;
        Ok(())
    }

    fn load(&self) -> Result<(), String> {
        self.loaded.store(false, Ordering::SeqCst);
        *self.load_error.lock().unwrap() = None;
        if !Path::new(&self.path).exists() {
            self.loaded.store(true, Ordering::SeqCst);
            return Ok(());
        }
        let data = match std::fs::read(&self.path) {
            Ok(data) => data,
            Err(e) => {
                let message = format!(
                    "account preferences {} could not be read: {e}; refusing to overwrite them",
                    self.path
                );
                *self.load_error.lock().unwrap() = Some(message.clone());
                return Err(message);
            }
        };
        let document: Document = match serde_json::from_slice(&data) {
            Ok(document) => document,
            Err(e) => {
                let message = format!(
                    "account preferences {} are invalid: {e}; refusing to overwrite them",
                    self.path
                );
                *self.load_error.lock().unwrap() = Some(message.clone());
                return Err(message);
            }
        };
        if document.version > SCHEMA_VERSION {
            let message = format!(
                "account preferences schema version {} is newer than this API supports ({SCHEMA_VERSION})",
                document.version
            );
            *self.load_error.lock().unwrap() = Some(message.clone());
            return Err(message);
        }
        *self.inner.lock().unwrap() = document.users;
        self.loaded.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn save_locked(&self, users: &BTreeMap<String, InterfaceMode>) -> Result<(), String> {
        if self.path.is_empty() {
            return Ok(());
        }
        let document = Document {
            version: SCHEMA_VERSION,
            users: users.clone(),
        };
        let mut bytes = serde_json::to_vec_pretty(&document)
            .map_err(|e| format!("encoding account preferences: {e}"))?;
        bytes.push(b'\n');
        crate::chartsrepo::write_atomic(&self.path, &bytes, 0o600, 0o750)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_preference_round_trips_and_falls_back_when_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("account-preferences.json");
        let store = Preferences::new(path.to_str().unwrap());
        assert!(store.loaded());
        assert_eq!(
            store.resolved("Alice", InterfaceMode::Advanced),
            Resolved {
                mode: InterfaceMode::Advanced,
                explicit: false,
            }
        );
        store.set("Alice", Some(InterfaceMode::Easy)).unwrap();
        assert_eq!(
            store.resolved("alice", InterfaceMode::Advanced),
            Resolved {
                mode: InterfaceMode::Easy,
                explicit: true,
            }
        );
        assert!(!store.resolved("bob", InterfaceMode::Advanced).explicit);

        // A new instance reads the persisted uid-keyed value.
        let reloaded = Preferences::new(path.to_str().unwrap());
        assert!(reloaded.loaded());
        assert_eq!(reloaded.mode("ALICE"), Some(InterfaceMode::Easy));

        // Clearing removes the key and restores the setup default.
        reloaded.set("alice", None).unwrap();
        let cleared = Preferences::new(path.to_str().unwrap());
        assert_eq!(cleared.mode("alice"), None);
        assert_eq!(
            cleared.resolved("alice", InterfaceMode::Advanced).mode,
            InterfaceMode::Advanced
        );
    }

    #[test]
    fn a_corrupt_or_newer_file_fails_closed_for_writes_but_reads_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("account-preferences.json");
        std::fs::write(&path, b"{not json").unwrap();
        let store = Preferences::new(path.to_str().unwrap());
        assert!(!store.loaded());
        assert_eq!(
            store.resolved("alice", InterfaceMode::Easy).mode,
            InterfaceMode::Easy
        );
        assert!(store.set("alice", Some(InterfaceMode::Advanced)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{not json");

        std::fs::write(&path, br#"{"version": 99, "users": {}}"#).unwrap();
        let newer = Preferences::new(path.to_str().unwrap());
        assert!(!newer.loaded());
        assert!(newer.set("alice", Some(InterfaceMode::Easy)).is_err());
        assert_eq!(
            std::fs::read(&path).unwrap(),
            br#"{"version": 99, "users": {}}"#
        );
    }

    #[test]
    fn an_in_memory_store_still_works() {
        let store = Preferences::new("");
        assert!(store.loaded());
        store.set("alice", Some(InterfaceMode::Advanced)).unwrap();
        assert_eq!(store.mode("alice"), Some(InterfaceMode::Advanced));
        assert!(store.resolved("alice", InterfaceMode::Easy).explicit);
    }
}
