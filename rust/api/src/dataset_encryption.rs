//! ZFS native encryption planning and key custody (FR-ENC).
//!
//! API-side counterpart of `naslos_agent::zfs::encryption`. The API validates
//! first so a create request fails with a 400 before it reaches the agent, and
//! the agent validates again because the API is not the only caller it trusts.
//!
//! Key custody is the API's job: it generates a 32-byte raw key with the OS
//! CSPRNG, stores it in a Kubernetes Secret, and sends it to the agent only over
//! the authenticated API→agent channel. Key bytes are never returned, logged,
//! exported, put in argv or treated as a dataset option. `RawKey` redacts its
//! `Debug` output and zeroes its buffer on drop.
//!
//! Passphrase-keyed datasets are supported: the operator passphrase travels
//! once over the authenticated API→agent channel and is never persisted.
//! Encrypted send/receive and raw Buddy sends remain **[OPEN]** (FR-ENC-07/08;
//! see `docs/dataset-encryption.md`).

use crate::kube::is_dns1123_subdomain;
use base64::Engine as _;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashMap;

/// A raw ZFS dataset key is always 32 random bytes.
pub const KEY_BYTES: usize = 32;

/// Prefix of every dataset-key Secret. The API only reads Secrets under this
/// prefix in its dedicated key namespace.
pub const KEY_SECRET_PREFIX: &str = "naslos-dataset-key-";

/// Annotation that binds a key Secret to the exact dataset it belongs to.
pub const DATASET_ANNOTATION: &str = "naslos.local/dataset";

/// Default namespace for dataset key Secrets (overridable in the chart).
pub const DEFAULT_KEYS_NAMESPACE: &str = "naslos-keys";

/// The encryption ciphers ZFS offers on the Talos ZFS build (`on` is the
/// documented alias for `aes-256-gcm`).
pub const SUPPORTED_ALGORITHMS: [&str; 6] = [
    "aes-128-ccm",
    "aes-192-ccm",
    "aes-256-ccm",
    "aes-128-gcm",
    "aes-192-gcm",
    "aes-256-gcm",
];

/// Key formats the planner accepts (`hex` is excluded).
pub const SUPPORTED_KEY_FORMATS: [&str; 2] = ["passphrase", "raw"];

/// The encryption cipher suite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncryptionAlgorithm {
    Aes128Ccm,
    Aes192Ccm,
    Aes256Ccm,
    Aes128Gcm,
    Aes192Gcm,
    Aes256Gcm,
}

impl EncryptionAlgorithm {
    /// Parse an allow-listed `encryption=` value; `on` normalises to AES-256-GCM.
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "on" | "aes-256-gcm" => Self::Aes256Gcm,
            "aes-128-ccm" => Self::Aes128Ccm,
            "aes-192-ccm" => Self::Aes192Ccm,
            "aes-256-ccm" => Self::Aes256Ccm,
            "aes-128-gcm" => Self::Aes128Gcm,
            "aes-192-gcm" => Self::Aes192Gcm,
            _ => return None,
        })
    }

    /// The canonical `zfs` property value (never `on`).
    pub fn as_zfs_value(self) -> &'static str {
        match self {
            Self::Aes128Ccm => "aes-128-ccm",
            Self::Aes192Ccm => "aes-192-ccm",
            Self::Aes256Ccm => "aes-256-ccm",
            Self::Aes128Gcm => "aes-128-gcm",
            Self::Aes192Gcm => "aes-192-gcm",
            Self::Aes256Gcm => "aes-256-gcm",
        }
    }
}

/// How the dataset key is supplied when it is loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyFormat {
    /// A generated 32-byte keyfile held by the key store (implemented).
    Raw,
    /// An operator passphrase processed through PBKDF2 ([OPEN]).
    Passphrase,
}

impl KeyFormat {
    /// Parse an allow-listed `keyformat=` value (`hex` is rejected).
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "raw" => Some(Self::Raw),
            "passphrase" => Some(Self::Passphrase),
            _ => None,
        }
    }

    /// The canonical `zfs` property value.
    pub fn as_zfs_value(self) -> &'static str {
        match self {
            Self::Raw => "raw",
            Self::Passphrase => "passphrase",
        }
    }
}

/// A validated encryption request: shape only, no key material.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncryptionPlan {
    pub algorithm: EncryptionAlgorithm,
    pub key_format: KeyFormat,
}

impl EncryptionPlan {
    /// Stable `"<algorithm>,<keyformat>"` form used by the shared fixture.
    pub fn label(self) -> String {
        format!(
            "{},{}",
            self.algorithm.as_zfs_value(),
            self.key_format.as_zfs_value()
        )
    }
}

/// A raw 32-byte dataset key whose `Debug` output never exposes the bytes.
pub struct RawKey([u8; KEY_BYTES]);

impl RawKey {
    /// Generate a key with the OS CSPRNG.
    pub fn generate() -> Result<Self, String> {
        let mut bytes = [0u8; KEY_BYTES];
        getrandom::fill(&mut bytes).map_err(|e| format!("generating the dataset key: {e}"))?;
        Ok(Self(bytes))
    }

    /// Validate and copy key bytes received from a Secret or an agent response.
    pub fn from_slice(bytes: &[u8]) -> Result<Self, String> {
        validate_raw_key(bytes)?;
        let mut key = [0u8; KEY_BYTES];
        key.copy_from_slice(bytes);
        Ok(Self(key))
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn to_base64(&self) -> String {
        base64::engine::general_purpose::STANDARD.encode(self.0)
    }
}

impl std::fmt::Debug for RawKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RawKey(<redacted>)")
    }
}

impl Drop for RawKey {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

/// Validate raw key material. The error deliberately reports only the length
/// rule, never the bytes.
pub fn validate_raw_key(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() != KEY_BYTES {
        return Err(format!(
            "a raw ZFS dataset key must be exactly {KEY_BYTES} bytes"
        ));
    }
    Ok(())
}

/// The namespace chart-deployed key Secrets live in. A namespace is not a
/// secret; the error path in the API reports it without key material.
pub fn keys_namespace() -> String {
    std::env::var("DATASET_KEYS_NAMESPACE")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_KEYS_NAMESPACE.to_string())
}

/// Validate a dataset-key Secret name before it is used with `kubectl`.
pub fn validate_key_secret_name(name: &str) -> Result<(), String> {
    if !name.starts_with(KEY_SECRET_PREFIX) || !is_dns1123_subdomain(name) {
        return Err(format!("invalid dataset key Secret name {name:?}"));
    }
    Ok(())
}

/// The mountpoint a dataset is expected to expose. ZFS reports a stored
/// `mountpoint` even for a locked dataset, but a dataset with an inherited or
/// cleared mountpoint reports an empty value or `none`; in that case fall back
/// to the platform convention `/var/mnt/<pool>/<relative path>` so a locked
/// path is still matched against the place it would have been mounted.
pub fn dataset_mountpoint(dataset: &crate::agent::Dataset) -> Option<String> {
    let mountpoint = dataset.mountpoint.trim().trim_end_matches('/');
    if !mountpoint.is_empty() && mountpoint != "none" && mountpoint != "-" {
        return Some(mountpoint.to_string());
    }
    let (pool, rest) = dataset.name.split_once('/')?;
    if pool.is_empty() || rest.is_empty() {
        return None;
    }
    Some(format!("/var/mnt/{pool}/{rest}"))
}

/// Whether a dataset uses ZFS native encryption. Encryption is a create-time
/// property: it is `off`/`-` for a plain dataset and a cipher otherwise.
pub fn dataset_is_encrypted(dataset: &crate::agent::Dataset) -> bool {
    !dataset.encryption.is_empty() && dataset.encryption != "off" && dataset.encryption != "-"
}

/// Whether a dataset is encrypted and its key is not loaded (locked).
pub fn dataset_is_locked(dataset: &crate::agent::Dataset) -> bool {
    dataset_is_encrypted(dataset) && dataset.keystatus == "unavailable"
}

/// The locked dataset that backs `path` (equal to its mountpoint or beneath
/// it). Matching is component-boundary aware, so `/var/mnt/tank/a` is not
/// considered beneath `/var/mnt/tank/ab`.
///
/// The deepest covering dataset is selected first, then its lock state is
/// evaluated. A nested encryption root is independent of its parent's key, so
/// an unlocked child under a locked ancestor is readable and must not be
/// refused; a locked child still wins over its parent.
pub fn locked_dataset_for_path<'a>(
    path: &str,
    datasets: &'a [crate::agent::Dataset],
) -> Option<&'a crate::agent::Dataset> {
    let path = crate::shares::clean_path(path);
    if !path.starts_with('/') {
        return None;
    }
    datasets
        .iter()
        .filter_map(|dataset| dataset_mountpoint(dataset).map(|mp| (dataset, mp)))
        .filter(|(_, mountpoint)| {
            path == *mountpoint || path.starts_with(&format!("{mountpoint}/"))
        })
        .max_by_key(|(_, mountpoint)| mountpoint.len())
        .map(|(dataset, _)| dataset)
        .filter(|dataset| dataset_is_locked(dataset))
}

/// One locked encrypted dataset, as reported to the dashboard and the
/// share/app reconcile status.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LockedDataset {
    pub name: String,
    pub mountpoint: String,
    #[serde(rename = "encryptionRoot")]
    pub encryption_root: String,
}

/// Every locked encrypted dataset with the mountpoint it would expose.
pub fn locked_datasets(datasets: &[crate::agent::Dataset]) -> Vec<LockedDataset> {
    let mut out: Vec<LockedDataset> = datasets
        .iter()
        .filter(|dataset| dataset_is_locked(dataset))
        .filter_map(|dataset| {
            dataset_mountpoint(dataset).map(|mountpoint| LockedDataset {
                name: dataset.name.clone(),
                mountpoint,
                encryption_root: dataset.encryption_root.clone(),
            })
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Deterministic Secret name for a dataset.
///
/// A readable slug plus a truncated SHA-256 digest keeps the name stable across
/// restarts, DNS-1123 safe for any dataset charset, and collision-resistant even
/// when two datasets slug identically.
pub fn secret_name_for_dataset(dataset: &str) -> Result<String, String> {
    let dataset = dataset.trim();
    if dataset.is_empty() {
        return Err("dataset name is required".into());
    }

    // `naslos-dataset-key-` is 19 bytes, the `-` and 16-hex digest add 17, so
    // the readable slug may use at most 27 bytes to stay inside the 63-char
    // DNS-1123 label limit.
    let mut slug = String::with_capacity(27);
    for ch in dataset.chars() {
        if slug.len() >= 27 {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "dataset" } else { slug };

    let digest = Sha256::digest(dataset.as_bytes());
    let hash: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    let name = format!("{KEY_SECRET_PREFIX}{slug}-{hash}");
    validate_key_secret_name(&name)?;
    Ok(name)
}

/// The Secret object for a new dataset key. The key exists only in `data.key`
/// (base64, which is what the Kubernetes API expects); metadata carries the
/// dataset name for verification, never the key.
pub fn key_secret_object(
    dataset: &str,
    key: &RawKey,
    namespace: &str,
) -> Result<serde_json::Value, String> {
    let name = secret_name_for_dataset(dataset)?;
    Ok(json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": {
            "name": name,
            "namespace": namespace,
            "labels": {
                "app.kubernetes.io/name": "naslos",
                "app.kubernetes.io/component": "dataset-key",
                "naslos.local/component": "dataset-key"
            },
            "annotations": { "naslos.local/dataset": dataset }
        },
        "type": "Opaque",
        "data": { "key": key.to_base64() }
    }))
}

/// A Secret that holds the current key (`data.key`) and a staged next key
/// (`data.keyNext`) during a raw-key rotation (FR-ENC-10).
///
/// Storing both keys makes a rotation crash-safe: if the process dies after
/// `zfs change-key` but before the Secret is promoted, both the old and new key
/// are still on disk, and the old key can be restored. When there was no
/// previous raw key (a passphrase-keyed dataset), only `data.keyNext` is
/// written; the promotion step rewrites it as `data.key`.
pub fn key_secret_object_with_next(
    dataset: &str,
    previous: Option<&RawKey>,
    next: &RawKey,
    namespace: &str,
) -> Result<serde_json::Value, String> {
    let name = secret_name_for_dataset(dataset)?;
    let mut data = std::collections::BTreeMap::new();
    if let Some(previous) = previous {
        data.insert("key", previous.to_base64());
    }
    data.insert("keyNext", next.to_base64());
    Ok(json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": {
            "name": name,
            "namespace": namespace,
            "labels": {
                "app.kubernetes.io/name": "naslos",
                "app.kubernetes.io/component": "dataset-key",
                "naslos.local/component": "dataset-key"
            },
            "annotations": { "naslos.local/dataset": dataset }
        },
        "type": "Opaque",
        "data": data
    }))
}

/// Extract and validate the raw key from a `kubectl get secret -o json` object.
///
/// The dataset annotation must match exactly: a hash collision or a renamed
/// object must never load the wrong key. Errors never include the encoded key.
pub fn parse_key_secret(secret: &serde_json::Value, dataset: &str) -> Result<RawKey, String> {
    let annotated = secret
        .pointer("/metadata/annotations")
        .and_then(|a| a.get(DATASET_ANNOTATION))
        .and_then(|v| v.as_str());
    if annotated != Some(dataset) {
        return Err("the dataset key Secret does not belong to this dataset".into());
    }

    let encoded = secret
        .pointer("/data/key")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "the dataset key Secret has no key material".to_string())?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| "the dataset key Secret key is not valid base64".to_string())?;
    RawKey::from_slice(&decoded)
}

/// Where a candidate key came from in a dataset-key Secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeySource {
    /// `data.key` — the promoted current key.
    Current,
    /// `data.keyNext` — staged by an interrupted rotation. If ZFS already
    /// applied it, this is the real current key; the next successful unlock
    /// promotes it.
    Next,
}

/// Every usable key in a dataset-key Secret, current first then any staged
/// `keyNext`.
///
/// A raw-key rotation stages the new key as `data.keyNext` before
/// `zfs change-key` and promotes it afterwards. If the process dies in between,
/// the Secret keeps the old `data.key` and the new `data.keyNext`; returning
/// both lets an unlock try the new key and recover, instead of failing on a
/// stale `data.key`. Errors never include the encoded key.
pub fn parse_key_secret_candidates(
    secret: &serde_json::Value,
    dataset: &str,
) -> Result<Vec<(KeySource, RawKey)>, String> {
    let annotated = secret
        .pointer("/metadata/annotations")
        .and_then(|a| a.get(DATASET_ANNOTATION))
        .and_then(|v| v.as_str());
    if annotated != Some(dataset) {
        return Err("the dataset key Secret does not belong to this dataset".into());
    }

    let mut candidates = Vec::new();
    for (field, source) in [("key", KeySource::Current), ("keyNext", KeySource::Next)] {
        let Some(encoded) = secret
            .pointer(&format!("/data/{field}"))
            .and_then(|v| v.as_str())
        else {
            continue;
        };
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|_| format!("the dataset key Secret {field} is not valid base64"))?;
        let key = RawKey::from_slice(&decoded)
            .map_err(|e| format!("the dataset key Secret {field} is invalid: {e}"))?;
        candidates.push((source, key));
    }
    if candidates.is_empty() {
        return Err("the dataset key Secret has no key material".into());
    }
    Ok(candidates)
}

/// Parse and validate the encryption shape of a dataset-create request.
///
/// `Ok(None)` means the request does not ask for encryption. A malformed
/// request is an error. A well-formed request returns the plan; the caller
/// still decides whether that key format is implemented.
pub fn parse_plan(options: &HashMap<String, String>) -> Result<Option<EncryptionPlan>, String> {
    let encryption = options.get("encryption").map(|v| v.trim());
    let has_key_format = options.contains_key("keyformat");
    let has_key_location = options.contains_key("keylocation");

    let Some(encryption) = encryption else {
        if has_key_format || has_key_location {
            return Err(
                "keyformat/keylocation require encryption to be set on the same create request"
                    .into(),
            );
        }
        return Ok(None);
    };

    if encryption == "off" {
        if has_key_format || has_key_location {
            return Err("encryption=off cannot be combined with keyformat or keylocation".into());
        }
        return Ok(None);
    }

    let Some(algorithm) = EncryptionAlgorithm::parse(encryption) else {
        return Err(format!(
            "unsupported encryption {encryption:?} (supported: on, {})",
            SUPPORTED_ALGORITHMS.join(", ")
        ));
    };

    let Some(raw_format) = options.get("keyformat").map(|v| v.trim()) else {
        return Err("keyformat is required for an encrypted dataset (raw or passphrase)".into());
    };
    let Some(key_format) = KeyFormat::parse(raw_format) else {
        return Err(format!(
            "unsupported keyformat {raw_format:?} (supported: {})",
            SUPPORTED_KEY_FORMATS.join(", ")
        ));
    };

    if has_key_location {
        return Err(
            "keylocation must not be supplied by a create request; the agent chooses it from the key store"
                .into(),
        );
    }

    // zfsprops(7): encrypted datasets may not use copies=3.
    if options.get("copies").map(|v| v.trim()) == Some("3") {
        return Err("encrypted datasets cannot use copies=3".into());
    }

    Ok(Some(EncryptionPlan {
        algorithm,
        key_format,
    }))
}

/// Validate a dataset-create option map for encryption.
///
/// Both raw-key and passphrase-keyed creates are supported (FR-ENC-02/05); the
/// key or passphrase itself travels separately, never as a dataset option.
pub fn validate_create_options(options: &HashMap<String, String>) -> Result<(), String> {
    // A well-formed plan (raw or passphrase) is acceptable; anything malformed
    // is already rejected by `parse_plan`.
    parse_plan(options).map(|_| ())
}

/// The passphrase length window ZFS enforces (`MIN/MAX_PASSPHRASE_LEN`).
pub const MIN_PASSPHRASE_LEN: usize = 8;
pub const MAX_PASSPHRASE_LEN: usize = 512;

/// Validate an operator passphrase before it is sent to the agent.
///
/// The agent validates again; doing it here turns a bad passphrase into a 400
/// before any host command runs. A passphrase must be a single line (a newline
/// would split it on the agent's stdin pipe), contain no NUL, and fit ZFS's
/// 8..=512-byte window. Errors never echo the value.
pub fn validate_passphrase(passphrase: &str) -> Result<(), String> {
    if passphrase.contains('\n') || passphrase.contains('\r') || passphrase.contains('\0') {
        return Err("a passphrase must be a single line without NUL bytes".into());
    }
    let len = passphrase.len();
    if len < MIN_PASSPHRASE_LEN {
        return Err(format!(
            "a passphrase must be at least {MIN_PASSPHRASE_LEN} characters"
        ));
    }
    if len > MAX_PASSPHRASE_LEN {
        return Err(format!(
            "a passphrase must be at most {MAX_PASSPHRASE_LEN} characters"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(raw: &str) -> HashMap<String, String> {
        raw.split(';')
            .filter(|p| !p.is_empty())
            .map(|pair| {
                let (k, v) = pair.split_once('=').expect("key=value fixture entry");
                (k.to_string(), v.to_string())
            })
            .collect()
    }

    #[test]
    fn planner_matches_shared_fixture() {
        for line in include_str!("../../testdata/dataset_encryption.txt").lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (input, expected) = line
                .split_once('|')
                .expect("fixture line is input|expected");
            let result = parse_plan(&options(input));
            match expected {
                "none" => assert_eq!(result.unwrap(), None, "for {input:?}"),
                "err" => assert!(result.is_err(), "for {input:?}"),
                plan => {
                    let plan = plan.strip_prefix("plan:").expect("plan:<alg>,<format>");
                    assert_eq!(
                        result.unwrap().expect("a plan").label(),
                        plan,
                        "for {input:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn raw_key_and_passphrase_creates_are_both_accepted() {
        validate_create_options(&options("encryption=aes-256-gcm;keyformat=raw")).expect("raw key");
        validate_create_options(&options("encryption=on;keyformat=passphrase"))
            .expect("passphrase dataset");
    }

    #[test]
    fn passphrases_are_single_line_and_within_bounds() {
        assert!(validate_passphrase("correct horse battery staple").is_ok());
        for bad in ["short", "with\nnewline", "with\rreturn", "with\0nul"] {
            assert!(validate_passphrase(bad).is_err(), "{bad:?}");
        }
        assert!(validate_passphrase(&"a".repeat(MAX_PASSPHRASE_LEN + 1)).is_err());
        // The error never echoes the value.
        let err = validate_passphrase("hunter").unwrap_err();
        assert!(!err.contains("hunter"), "{err}");
    }

    #[test]
    fn key_location_is_never_caller_controlled() {
        let mut opts = options("encryption=aes-256-gcm;keyformat=raw");
        for location in [
            "file:///etc/shadow",
            "file:///var/lib/naslos/key",
            "https://example.invalid/key",
            "prompt",
        ] {
            opts.insert("keylocation".into(), location.into());
            let err = parse_plan(&opts).unwrap_err();
            assert!(err.contains("keylocation"), "{location}: {err}");
        }
    }

    #[test]
    fn generated_keys_are_32_bytes_and_redacted() {
        let key = RawKey::generate().expect("generate");
        assert_eq!(key.as_bytes().len(), KEY_BYTES);
        let other = RawKey::generate().expect("generate");
        assert_ne!(
            key.as_bytes(),
            other.as_bytes(),
            "the CSPRNG repeated a key"
        );

        let debug = format!("{key:?}");
        assert_eq!(debug, "RawKey(<redacted>)");
        assert!(!debug.contains(&key.to_base64()));

        let round_trip = base64::engine::general_purpose::STANDARD
            .decode(key.to_base64())
            .expect("valid base64");
        assert_eq!(round_trip, key.as_bytes());
    }

    #[test]
    fn raw_keys_must_be_exactly_32_bytes() {
        for length in [0, 1, 31, 33, 64] {
            let err = validate_raw_key(&vec![9u8; length]).unwrap_err();
            assert!(err.contains("32 bytes"), "{length}: {err}");
        }
        assert!(validate_raw_key(&[9u8; 32]).is_ok());
    }

    #[test]
    fn secret_names_are_deterministic_and_dns_safe() {
        let a = secret_name_for_dataset("tank/media").unwrap();
        assert_eq!(a, secret_name_for_dataset("tank/media").unwrap());
        assert!(a.starts_with(KEY_SECRET_PREFIX), "{a}");
        assert!(a.len() <= 63, "{a}");
        assert!(validate_key_secret_name(&a).is_ok(), "{a}");

        let long = secret_name_for_dataset("tank/backups/weekly-snapshots").unwrap();
        assert!(long.len() <= 63, "{long}");
        assert!(validate_key_secret_name(&long).is_ok(), "{long}");

        let b = secret_name_for_dataset("tank/media2").unwrap();
        assert_ne!(a, b);
        // A dataset with characters the slug cannot keep still maps safely and
        // distinctly.
        let c = secret_name_for_dataset("tank/a.b_c-d").unwrap();
        assert!(validate_key_secret_name(&c).is_ok(), "{c}");
        assert_ne!(c, secret_name_for_dataset("tank/a-b-c-d").unwrap());

        for bad in [
            "",
            "naslos-dataset-key-Upper",
            "naslos-dataset-key-../x",
            "other-name",
        ] {
            assert!(validate_key_secret_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn key_secret_object_keeps_the_key_out_of_metadata() {
        let key = RawKey::from_slice(&[3u8; 32]).unwrap();
        let object = key_secret_object("tank/media", &key, "naslos-keys").unwrap();
        assert_eq!(
            object["metadata"]["name"],
            secret_name_for_dataset("tank/media").unwrap()
        );
        assert_eq!(
            object["metadata"]["annotations"][DATASET_ANNOTATION],
            "tank/media"
        );
        assert!(!serde_json::to_string(&object["metadata"])
            .unwrap()
            .contains(&key.to_base64()));
        assert_eq!(
            parse_key_secret(&object, "tank/media").unwrap().as_bytes(),
            key.as_bytes()
        );
    }

    #[test]
    fn key_secret_parsing_refuses_mismatches_without_echoing_the_key() {
        let key = RawKey::from_slice(&[5u8; 32]).unwrap();
        let object = key_secret_object("tank/media", &key, "naslos-keys").unwrap();
        let encoded = key.to_base64();

        for other in ["tank/other", ""] {
            let err = parse_key_secret(&object, other).unwrap_err();
            assert!(err.contains("does not belong"), "{err}");
            assert!(!err.contains(&encoded), "the error leaked the key: {err}");
        }

        let mut missing = object.clone();
        missing["data"] = json!({});
        let err = parse_key_secret(&missing, "tank/media").unwrap_err();
        assert!(err.contains("no key material"), "{err}");
        assert!(!err.contains(&encoded), "{err}");

        let mut bad_base64 = object.clone();
        bad_base64["data"]["key"] = json!("not base64!");
        let err = parse_key_secret(&bad_base64, "tank/media").unwrap_err();
        assert!(err.contains("not valid base64"), "{err}");

        let mut short = object;
        short["data"]["key"] = json!(base64::engine::general_purpose::STANDARD.encode([1u8; 31]));
        let err = parse_key_secret(&short, "tank/media").unwrap_err();
        assert!(err.contains("32 bytes"), "{err}");
    }

    #[test]
    fn staged_rotation_secret_keeps_both_keys_and_never_claims_a_full_restore() {
        let old = RawKey::from_slice(&[1u8; 32]).unwrap();
        let next = RawKey::from_slice(&[2u8; 32]).unwrap();

        // A raw dataset keeps the old key at data.key and stages the new one.
        let staged =
            key_secret_object_with_next("tank/media", Some(&old), &next, "naslos-keys").unwrap();
        assert_eq!(staged["data"]["key"], json!(old.to_base64()));
        assert_eq!(staged["data"]["keyNext"], json!(next.to_base64()));
        // The promoted key parses as the dataset key.
        let promoted = key_secret_object("tank/media", &next, "naslos-keys").unwrap();
        assert_eq!(
            parse_key_secret(&promoted, "tank/media")
                .unwrap()
                .as_bytes(),
            next.as_bytes()
        );

        // A passphrase dataset (no previous key) stages only the next key.
        let first = key_secret_object_with_next("tank/media", None, &next, "naslos-keys").unwrap();
        assert!(first["data"].get("key").is_none(), "{first}");
        assert_eq!(first["data"]["keyNext"], json!(next.to_base64()));
    }

    #[test]
    fn candidates_return_the_current_key_then_a_staged_next_key() {
        let old = RawKey::from_slice(&[1u8; 32]).unwrap();
        let next = RawKey::from_slice(&[2u8; 32]).unwrap();
        let staged =
            key_secret_object_with_next("tank/media", Some(&old), &next, "naslos-keys").unwrap();

        let candidates = parse_key_secret_candidates(&staged, "tank/media").unwrap();
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].0, KeySource::Current);
        assert_eq!(candidates[0].1.as_bytes(), old.as_bytes());
        assert_eq!(candidates[1].0, KeySource::Next);
        assert_eq!(candidates[1].1.as_bytes(), next.as_bytes());

        // The candidate parser never echoes key bytes in its errors.
        let mut wrong = staged;
        wrong["metadata"]["annotations"]["naslos.local/dataset"] = json!("tank/other");
        let err = parse_key_secret_candidates(&wrong, "tank/media").unwrap_err();
        assert!(err.contains("does not belong"), "{err}");
        assert!(!err.contains(&old.to_base64()), "{err}");
    }

    fn dataset(
        name: &str,
        mountpoint: &str,
        encryption: &str,
        keystatus: &str,
    ) -> crate::agent::Dataset {
        crate::agent::Dataset {
            name: name.to_string(),
            mountpoint: mountpoint.to_string(),
            encryption: encryption.to_string(),
            keystatus: keystatus.to_string(),
            encryption_root: name.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn a_locked_dataset_matches_its_mountpoint_and_descendants_only() {
        let datasets = vec![
            dataset("tank", "/var/mnt/tank", "off", "none"),
            dataset(
                "tank/locked",
                "/var/mnt/tank/locked",
                "aes-256-gcm",
                "unavailable",
            ),
        ];

        // The mountpoint itself and anything beneath it is on the locked
        // dataset.
        assert_eq!(
            locked_dataset_for_path("/var/mnt/tank/locked", &datasets).map(|d| d.name.as_str()),
            Some("tank/locked")
        );
        assert_eq!(
            locked_dataset_for_path("/var/mnt/tank/locked/media/movies", &datasets)
                .map(|d| d.name.as_str()),
            Some("tank/locked")
        );

        // A sibling with a shared prefix is NOT beneath it: /tank/locked2 must
        // not match /tank/locked.
        assert!(locked_dataset_for_path("/var/mnt/tank/locked2", &datasets).is_none());
        assert!(locked_dataset_for_path("/var/mnt/tank/locked-other", &datasets).is_none());
        // An unencrypted sibling is not locked.
        assert!(locked_dataset_for_path("/var/mnt/tank/free", &datasets).is_none());
    }

    #[test]
    fn a_nested_encryption_root_wins_over_its_parent() {
        let datasets = vec![
            dataset("tank", "/var/mnt/tank", "off", "none"),
            dataset(
                "tank/outer",
                "/var/mnt/tank/outer",
                "aes-256-gcm",
                "unavailable",
            ),
            // A nested encryption root has an independent key. When it is
            // locked the deeper root is the specific match.
            dataset(
                "tank/outer/inner",
                "/var/mnt/tank/outer/inner",
                "aes-256-gcm",
                "unavailable",
            ),
        ];
        assert_eq!(
            locked_dataset_for_path("/var/mnt/tank/outer/inner/dir", &datasets)
                .map(|d| d.name.as_str()),
            Some("tank/outer/inner"),
        );
        assert_eq!(
            locked_dataset_for_path("/var/mnt/tank/outer/other", &datasets)
                .map(|d| d.name.as_str()),
            Some("tank/outer"),
        );
    }

    #[test]
    fn an_unlocked_nested_root_is_not_shadowed_by_its_locked_parent() {
        // The nested root's key is independent: with its key loaded it is
        // readable even though the enclosing dataset is locked, so a path
        // beneath it must NOT be refused.
        let datasets = vec![
            dataset(
                "tank/outer",
                "/var/mnt/tank/outer",
                "aes-256-gcm",
                "unavailable",
            ),
            dataset(
                "tank/outer/inner",
                "/var/mnt/tank/outer/inner",
                "aes-256-gcm",
                "available",
            ),
        ];
        assert!(locked_dataset_for_path("/var/mnt/tank/outer/inner/dir", &datasets).is_none());
        // A sibling that is only under the locked parent is still refused.
        assert_eq!(
            locked_dataset_for_path("/var/mnt/tank/outer/other", &datasets)
                .map(|d| d.name.as_str()),
            Some("tank/outer"),
        );
    }

    #[test]
    fn a_locked_dataset_without_a_mountpoint_uses_the_platform_convention() {
        // A locked dataset reports `mountpoint` from ZFS even when unmounted,
        // but an inherited/cleared value must still match the conventional
        // path so an empty mountpoint can never be served.
        let locked = dataset("tank/locked", "none", "aes-256-gcm", "unavailable");
        assert_eq!(
            locked_dataset_for_path("/var/mnt/tank/locked/a", std::slice::from_ref(&locked))
                .map(|d| d.name.as_str()),
            Some("tank/locked")
        );

        let empty = dataset("tank/locked", "", "aes-256-gcm", "unavailable");
        assert_eq!(
            dataset_mountpoint(&empty).as_deref(),
            Some("/var/mnt/tank/locked")
        );
    }

    #[test]
    fn locked_datasets_lists_only_locked_encrypted_roots() {
        let datasets = vec![
            dataset("tank", "/var/mnt/tank", "off", "none"),
            dataset(
                "tank/open",
                "/var/mnt/tank/open",
                "aes-256-gcm",
                "available",
            ),
            dataset(
                "tank/shut",
                "/var/mnt/tank/shut",
                "aes-256-gcm",
                "unavailable",
            ),
        ];
        let locked = locked_datasets(&datasets);
        assert_eq!(locked.len(), 1);
        assert_eq!(locked[0].name, "tank/shut");
        assert_eq!(locked[0].mountpoint, "/var/mnt/tank/shut");
        assert_eq!(locked[0].encryption_root, "tank/shut");
    }

    #[test]
    fn a_path_outside_any_dataset_is_never_locked() {
        let datasets = vec![dataset(
            "tank/locked",
            "/var/mnt/tank/locked",
            "aes-256-gcm",
            "unavailable",
        )];
        assert!(locked_dataset_for_path("/etc/passwd", &datasets).is_none());
        assert!(locked_dataset_for_path("relative/path", &datasets).is_none());
    }
}
