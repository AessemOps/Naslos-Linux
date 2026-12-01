//! ZFS native encryption: create, unlock/lock, key rotation and keyfile
//! handling (FR-ENC).
//!
//! The request-side half is a pure allow-list: it parses the encryption
//! *shape* a dataset-create request may ask for and validates it. The agent is
//! the only component that materialises key material for ZFS.
//!
//! A 32-byte raw key is written to a 0600 file on the host's tmpfs, used by
//! `zfs create`, `zfs load-key` or `zfs change-key`, and removed again. An
//! operator passphrase is fed to `zfs` on **stdin** (with `keylocation=prompt`)
//! and never written to disk. In every path key bytes and passphrases never
//! appear in argv, environment variables, `-o` properties, logs or errors.
//!
//! Encrypted send/receive and raw Buddy sends remain **[OPEN]** (FR-ENC-07/08;
//! see `docs/dataset-encryption.md`).

use super::dataset::validate_dataset_path;
use super::runner::join_host;
use super::validation::{ZfsError, ZfsResult};
use super::{ZfsClient, ZFS_BIN};
use crate::invalid;
use std::collections::HashMap;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// A raw ZFS dataset key is always 32 random bytes, regardless of the cipher.
pub const KEY_BYTES: usize = 32;

/// The host tmpfs directory the agent owns for transient key files.
pub const KEY_DIR_IN_HOST: &str = "/run/naslos-keys";

/// ZFS's minimum accepted passphrase length (`MIN_PASSPHRASE_LEN`). A shorter
/// passphrase makes `zfs` refuse the key; rejecting early keeps the error crisp
/// and, crucially, before any host command runs.
pub const MIN_PASSPHRASE_LEN: usize = 8;

/// ZFS's maximum accepted passphrase length (`MAX_PASSPHRASE_LEN`).
pub const MAX_PASSPHRASE_LEN: usize = 512;

/// The encryption ciphers ZFS offers on the Talos ZFS build.
///
/// `encryption=on` is accepted as the documented alias for `aes-256-gcm`
/// (zfsprops(7)) and normalised in [`EncryptionAlgorithm::parse`].
pub const SUPPORTED_ALGORITHMS: [&str; 6] = [
    "aes-128-ccm",
    "aes-192-ccm",
    "aes-256-ccm",
    "aes-128-gcm",
    "aes-192-gcm",
    "aes-256-gcm",
];

/// Key formats accepted by the planner. `hex` is deliberately excluded: it has
/// no operational advantage over `raw` for a generated key.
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
    /// Parse an allow-listed `encryption=` value. Values are case-sensitive and
    /// the ZFS default alias `on` normalises to AES-256-GCM.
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

/// A validated encryption request. It describes *shape* only; it carries no
/// key material, and the agent always chooses `keylocation`.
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

/// One-time secret material for creating, unlocking or rotating a dataset key.
///
/// A raw key is materialised as a 0600 tmpfs file for `zfs`; a passphrase is
/// fed to `zfs` on stdin. Neither is ever formatted into a log, an error, argv
/// or an `-o` property.
#[derive(Clone, Copy)]
pub enum KeyMaterial<'a> {
    Raw(&'a [u8]),
    Passphrase(&'a [u8]),
}

impl<'a> KeyMaterial<'a> {
    pub fn key_format(self) -> KeyFormat {
        match self {
            Self::Raw(_) => KeyFormat::Raw,
            Self::Passphrase(_) => KeyFormat::Passphrase,
        }
    }

    pub fn is_passphrase(self) -> bool {
        matches!(self, Self::Passphrase(_))
    }

    pub fn validate(self) -> ZfsResult<()> {
        match self {
            Self::Raw(key) => validate_raw_key(key),
            Self::Passphrase(passphrase) => validate_passphrase(passphrase),
        }
    }
}

impl std::fmt::Debug for KeyMaterial<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Raw(_) => f.write_str("KeyMaterial::Raw(<redacted>)"),
            Self::Passphrase(_) => f.write_str("KeyMaterial::Passphrase(<redacted>)"),
        }
    }
}

/// A transient byte buffer zeroised on drop, so passphrase copies do not
/// linger in freed heap allocations.
struct ZeroizingBytes(Vec<u8>);

impl ZeroizingBytes {
    fn as_slice(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for ZeroizingBytes {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

/// The bytes `zfs` reads as one line of key material on stdin.
///
/// With a non-TTY stdin ZFS takes **exactly one line** of key material and does
/// not prompt again: `get_key_material` only calls the interactive
/// `get_key_interactive` (which asks to re-enter the key) when
/// `isatty(stdin)`; otherwise it reads one line via `get_key_material_stream`.
/// This was verified empirically against zfs 2.4.4 with a piped stdin:
/// `printf 'passphrase\n' | zfs create … keylocation=prompt` then
/// `printf 'passphrase\n' | zfs load-key` both succeed. So the passphrase is
/// followed by a single `\n`; do not "fix" this by writing two lines. The
/// passphrase is validated to contain no other line break first, and the
/// buffer is zeroised on drop. Pinned by
/// `passphrase_create_writes_exactly_one_stdin_line`.
fn passphrase_line(passphrase: &[u8]) -> ZeroizingBytes {
    let mut line = Vec::with_capacity(passphrase.len() + 1);
    line.extend_from_slice(passphrase);
    line.push(b'\n');
    ZeroizingBytes(line)
}

/// Parse and validate the encryption shape of a dataset-create request.
///
/// `Ok(None)` means the request does not ask for encryption. A malformed
/// request is a validation error. A well-formed request returns the plan.
pub fn parse_plan(options: &HashMap<String, String>) -> ZfsResult<Option<EncryptionPlan>> {
    parse_plan_inner(options).map_err(ZfsError::Validation)
}

fn parse_plan_inner(options: &HashMap<String, String>) -> Result<Option<EncryptionPlan>, String> {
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

    // A caller-chosen location is either an arbitrary host file path or an
    // HTTP(S) URL (zfsprops(7) accepts both); the key store, not the request,
    // owns that decision (FR-ENC-03).
    if has_key_location {
        return Err(
            "keylocation must not be supplied by a create request; the agent chooses it from the key store"
                .into(),
        );
    }

    // zfsprops(7): encrypted datasets may not use copies=3 because encryption
    // metadata already occupies the slot the third copy would use.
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
/// The shape is always allow-listed; both raw-key and passphrase-keyed datasets
/// are implemented (FR-ENC-02/05). The key or passphrase itself is never part
/// of the option map: the API sends it once, separately, over the authenticated
/// API→agent channel.
pub fn validate_create_options(options: &HashMap<String, String>) -> ZfsResult<()> {
    match parse_plan(options)? {
        None => Ok(()),
        // A well-formed raw or passphrase plan is acceptable; materialising it
        // is the create path's job.
        Some(_plan) => Ok(()),
    }
}

/// Validate raw key material before it is materialised for ZFS.
pub fn validate_raw_key(key: &[u8]) -> ZfsResult<()> {
    if key.len() != KEY_BYTES {
        return Err(invalid!(
            "a raw ZFS dataset key must be exactly {KEY_BYTES} bytes"
        ));
    }
    Ok(())
}

/// Validate a create/rotation passphrase before it is fed to ZFS.
///
/// ZFS enforces the same bounds (`validate_key` in `libzfs_crypto.c`); checking
/// here keeps a bad passphrase from reaching a host command. The passphrase
/// must be a single line (a newline would split it on the stdin pipe), contain
/// no NUL, and fit ZFS's 8..=512-byte window.
pub fn validate_passphrase(passphrase: &[u8]) -> ZfsResult<()> {
    if passphrase
        .iter()
        .any(|b| *b == b'\n' || *b == b'\r' || *b == 0)
    {
        return Err(invalid!(
            "a passphrase must be a single line without NUL bytes"
        ));
    }
    if passphrase.len() < MIN_PASSPHRASE_LEN {
        return Err(invalid!(
            "a passphrase must be at least {MIN_PASSPHRASE_LEN} characters"
        ));
    }
    if passphrase.len() > MAX_PASSPHRASE_LEN {
        return Err(invalid!(
            "a passphrase must be at most {MAX_PASSPHRASE_LEN} characters"
        ));
    }
    Ok(())
}

/// The in-host keyfile path for a dataset (the dataset name is validated first,
/// so no component can escape the key directory).
pub fn keyfile_in_host(dataset: &str) -> ZfsResult<String> {
    validate_dataset_path(dataset)?;
    if dataset.contains('\\') {
        return Err(invalid!(
            "dataset {dataset:?} cannot be used for a keyfile path"
        ));
    }
    Ok(format!("{}/{}.key", KEY_DIR_IN_HOST, dataset))
}

fn host_keyfile(host_root: &Path, dataset: &str) -> ZfsResult<(String, PathBuf)> {
    let in_host = keyfile_in_host(dataset)?;
    Ok((in_host.clone(), join_host(host_root, &in_host)))
}

/// Write a 0600 keyfile under the agent-owned tmpfs directory. The path is
/// replaced atomically enough for ZFS's immediate read: an existing regular
/// file or symlink is removed first and `create_new` refuses a raced symlink.
fn write_keyfile_at(host_root: &Path, dataset: &str, key: &[u8]) -> ZfsResult<String> {
    validate_raw_key(key)?;
    let (in_host, path) = host_keyfile(host_root, dataset)?;
    let parent = path
        .parent()
        .ok_or_else(|| ZfsError::Other("the keyfile path has no parent".into()))?;

    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)
        .map_err(|e| ZfsError::Other(format!("creating the dataset key directory: {e}")))?;
    let _ = std::fs::set_permissions(
        join_host(host_root, KEY_DIR_IN_HOST),
        std::fs::Permissions::from_mode(0o700),
    );

    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        if meta.file_type().is_dir() {
            return Err(ZfsError::Other(
                "the dataset key path is a directory".into(),
            ));
        }
        std::fs::remove_file(&path)
            .map_err(|e| ZfsError::Other(format!("replacing the dataset key file: {e}")))?;
    }

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| ZfsError::Other(format!("writing the dataset key file: {e}")))?;
    if let Err(e) = file.write_all(key).and_then(|_| file.sync_all()) {
        let _ = std::fs::remove_file(&path);
        return Err(ZfsError::Other(format!(
            "writing the dataset key file: {e}"
        )));
    }
    Ok(in_host)
}

/// Remove a transient keyfile; a missing file is success, and a directory at
/// the path is refused rather than followed.
fn remove_keyfile_at(host_root: &Path, dataset: &str) -> ZfsResult<()> {
    let (_, path) = host_keyfile(host_root, dataset)?;
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_dir() => Err(ZfsError::Other(
            "the dataset key path is a directory".into(),
        )),
        Ok(_) => std::fs::remove_file(&path)
            .map_err(|e| ZfsError::Other(format!("removing the dataset key file: {e}"))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(ZfsError::Other(format!(
            "checking the dataset key file: {e}"
        ))),
    }
}

/// Owns a transient keyfile and removes it on every exit path, including
/// handler cancellation after an await. Callers on success paths must call
/// [`KeyfileGuard::remove`] and propagate its error: a leftover 0600 file is
/// still key material even though it is unlinked at the next reboot.
struct KeyfileGuard<'a> {
    host_root: &'a Path,
    dataset: String,
    written: bool,
}

impl<'a> KeyfileGuard<'a> {
    fn new(host_root: &'a Path, dataset: &str) -> Self {
        Self {
            host_root,
            dataset: dataset.to_string(),
            written: false,
        }
    }

    fn write(&mut self, key: &[u8]) -> ZfsResult<String> {
        let path = write_keyfile_at(self.host_root, &self.dataset, key)?;
        self.written = true;
        Ok(path)
    }

    /// Remove the file now and propagate a failure. The guard stays armed on
    /// failure so its `Drop` retries once and logs the residual path.
    fn remove(&mut self) -> ZfsResult<()> {
        if !self.written {
            return Ok(());
        }
        remove_keyfile_at(self.host_root, &self.dataset)?;
        self.written = false;
        Ok(())
    }
}

impl Drop for KeyfileGuard<'_> {
    fn drop(&mut self) {
        if self.written {
            if let Err(e) = remove_keyfile_at(self.host_root, &self.dataset) {
                tracing::error!(
                    "transient keyfile for {} could not be removed: {}",
                    self.dataset,
                    e
                );
            }
        }
    }
}

fn normalise_property(value: &str) -> String {
    let value = value.trim();
    if value == "-" {
        String::new()
    } else {
        value.to_string()
    }
}

fn normalise_keystatus(value: &str) -> String {
    let value = value.trim();
    if value.is_empty() || value == "-" {
        "none".to_string()
    } else {
        value.to_string()
    }
}

fn parse_properties(out: &str) -> HashMap<String, String> {
    out.lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect()
}

fn build_create_argv(
    name: &str,
    options: &HashMap<String, String>,
    key_location: Option<&str>,
) -> Vec<String> {
    let mut argv: Vec<String> = vec!["create".into(), "-p".into()];
    let mut keys: Vec<&String> = options.keys().collect();
    keys.sort();
    for k in keys {
        argv.push("-o".into());
        argv.push(format!("{}={}", k, options[k].trim()));
    }
    if let Some(location) = key_location {
        argv.push("-o".into());
        argv.push(format!("keylocation={location}"));
    }
    argv.push(name.to_string());
    argv
}

/// Whether a `zfs list` failure proves the exact dataset is absent. Any other
/// failure must be propagated: treating it as "absent" could make a create run
/// over an existing dataset and a later rollback destroy it.
fn dataset_proven_absent(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    lower.contains("dataset does not exist") || lower.contains("no such pool")
}

impl ZfsClient {
    /// Read `encryption`, `keystatus`, `encryptionroot` and `mounted` for one
    /// dataset. `zfs get` is authoritative; list output is only a hint.
    pub async fn encryption_status(&self, dataset: &str) -> ZfsResult<super::EncryptionStatus> {
        validate_dataset_path(dataset)?;
        let out = self
            .host_exec(
                ZFS_BIN,
                &super::dataset::strings(&[
                    "get",
                    "-H",
                    "-o",
                    "property,value",
                    "encryption,keystatus,encryptionroot,keyformat,mounted",
                    dataset,
                ]),
            )
            .await
            .map_err(|e| {
                ZfsError::Other(format!(
                    "reading the encryption status of {dataset}: {}: {}",
                    e.output.trim(),
                    e.message
                ))
            })?;
        let props = parse_properties(&out);
        Ok(super::EncryptionStatus {
            name: dataset.to_string(),
            encryption: normalise_property(
                props.get("encryption").map(String::as_str).unwrap_or(""),
            ),
            keystatus: normalise_keystatus(
                props.get("keystatus").map(String::as_str).unwrap_or(""),
            ),
            encryption_root: normalise_property(
                props
                    .get("encryptionroot")
                    .map(String::as_str)
                    .unwrap_or(""),
            ),
            key_format: normalise_property(
                props.get("keyformat").map(String::as_str).unwrap_or(""),
            ),
            mounted: props.get("mounted").map(String::as_str) == Some("yes"),
        })
    }

    /// The dataset whose key must be loaded for this dataset (`self` for an
    /// encryption root, the ancestor otherwise).
    fn encryption_root(status: &super::EncryptionStatus) -> String {
        if status.encryption_root.is_empty() {
            status.name.clone()
        } else {
            status.encryption_root.clone()
        }
    }

    async fn exact_dataset_exists(&self, name: &str) -> ZfsResult<bool> {
        match self
            .host_exec(
                ZFS_BIN,
                &super::dataset::strings(&["list", "-H", "-o", "name", name]),
            )
            .await
        {
            Ok(out) => Ok(out.lines().any(|line| line.trim() == name)),
            Err(e) if dataset_proven_absent(&e.output) => Ok(false),
            Err(e) => Err(ZfsError::Other(format!(
                "checking whether dataset {name} exists: {}: {}",
                e.output.trim(),
                e.message
            ))),
        }
    }

    /// Destroy only a dataset this create is known to have produced. The
    /// caller must not invoke it when existence could not be proven.
    async fn rollback_created_dataset(&self, name: &str) {
        if matches!(self.exact_dataset_exists(name).await, Ok(true)) {
            let _ = self
                .host_exec(ZFS_BIN, &super::dataset::strings(&["destroy", name]))
                .await;
        }
    }

    /// Create an encrypted dataset with one-time secret material.
    ///
    /// A raw key is written to a 0600 tmpfs file, used as `keylocation`, and
    /// removed after `zfs create`. A passphrase is fed to `zfs create` on
    /// **stdin** (`keylocation=prompt`) and never written to disk. The exact
    /// dataset is verified afterwards because `zfs create -p` succeeds without
    /// applying properties when the target already exists (FR-ENC-06).
    pub async fn create_dataset_with_secret(
        &self,
        name: &str,
        options: &HashMap<String, String>,
        secret: Option<KeyMaterial<'_>>,
    ) -> ZfsResult<()> {
        super::dataset::validate_new_dataset_path(name)?;
        super::dataset::validate_dataset_options(options)?;
        // A create and a destroy of the same name must not interleave (the
        // existence check and the create are two host commands).
        let _dataset_guard = self.lock_dataset_mutation(name).await;

        let plan = parse_plan(options)?;
        let Some(plan) = plan else {
            if secret.is_some() {
                return Err(invalid!(
                    "key material was supplied for an unencrypted dataset"
                ));
            }
            // A concurrent plain create must not interleave between the
            // encrypted create's existence check and its create/rollback, and
            // an existing dataset must not be silently accepted by `-p`.
            let _guard = self.mutation_lock.lock().await;
            if self.exact_dataset_exists(name).await? {
                return Err(invalid!("dataset {name} already exists"));
            }
            return self.create_plain_dataset(name, options).await;
        };
        let secret =
            secret.ok_or_else(|| invalid!("an encrypted dataset needs its key material"))?;
        secret.validate()?;
        if secret.key_format() != plan.key_format {
            return Err(invalid!(
                "the supplied key material does not match keyformat={}",
                plan.key_format.as_zfs_value()
            ));
        }

        // Serialise with pool destruction and other keyed creates: the
        // existence check and create must not interleave.
        let _guard = self.mutation_lock.lock().await;
        if self.exact_dataset_exists(name).await? {
            return Err(invalid!("dataset {name} already exists"));
        }

        let mut keyfile = KeyfileGuard::new(&self.host_root, name);
        // A passphrase line is held in a zeroising buffer for the duration of
        // the create call; a raw key goes through the transient keyfile.
        let passphrase_stdin = match &secret {
            KeyMaterial::Passphrase(passphrase) => Some(passphrase_line(passphrase)),
            KeyMaterial::Raw(_) => None,
        };
        let (argv, stdin): (Vec<String>, Option<&[u8]>) = match &secret {
            KeyMaterial::Raw(key) => {
                let in_host = keyfile.write(key)?;
                let location = format!("file://{in_host}");
                (build_create_argv(name, options, Some(&location)), None)
            }
            KeyMaterial::Passphrase(_) => (
                build_create_argv(name, options, Some("prompt")),
                passphrase_stdin.as_ref().map(ZeroizingBytes::as_slice),
            ),
        };
        let created = match stdin {
            Some(stdin) => self.run_with_stdin(ZFS_BIN, &argv, stdin).await,
            None => self.host_exec(ZFS_BIN, &argv).await,
        };
        if let Err(e) = created {
            self.rollback_created_dataset(name).await;
            let _ = keyfile.remove();
            return Err(ZfsError::Other(format!(
                "creating encrypted dataset: {}: {}",
                e.output.trim(),
                e.message
            )));
        }

        let status = self.encryption_status(name).await;
        let verified = matches!(
            &status,
            Ok(status)
                if status.encryption == plan.algorithm.as_zfs_value()
                    && status.keystatus == "available"
                    && status.key_format == plan.key_format.as_zfs_value()
                    && (status.encryption_root.is_empty() || status.encryption_root == name)
        );
        if !verified {
            self.rollback_created_dataset(name).await;
            let _ = keyfile.remove();
            return match status {
                Ok(status) => Err(invalid!(
                    "the created dataset did not verify as {}-encrypted and unlocked (encryption={:?}, keystatus={:?})",
                    plan.algorithm.as_zfs_value(),
                    status.encryption,
                    status.keystatus
                )),
                Err(e) => Err(e),
            };
        }

        keyfile.remove()?;
        Ok(())
    }

    async fn create_plain_dataset(
        &self,
        name: &str,
        options: &HashMap<String, String>,
    ) -> ZfsResult<()> {
        let argv = build_create_argv(name, options, None);
        match self.host_exec(ZFS_BIN, &argv).await {
            Ok(_) => Ok(()),
            Err(e) => Err(ZfsError::Other(format!(
                "creating dataset: {}: {}",
                e.output.trim(),
                e.message
            ))),
        }
    }

    /// Load a dataset's key and verify it became available. Repeated unlock is
    /// idempotent.
    ///
    /// A raw key goes through a 0600 tmpfs file (`zfs load-key -L file://…`)
    /// that is removed afterwards. A passphrase is fed to `zfs load-key` on
    /// **stdin** (prompt) and never touches disk.
    pub async fn unlock_dataset(
        &self,
        dataset: &str,
        secret: KeyMaterial<'_>,
    ) -> ZfsResult<super::EncryptionStatus> {
        validate_dataset_path(dataset)?;
        secret.validate()?;
        let status = self.encryption_status(dataset).await?;
        if !status.is_encrypted() {
            return Err(invalid!("dataset {dataset} is not encrypted"));
        }
        if status.is_passphrase() != secret.is_passphrase() {
            return Err(invalid!(
                "the supplied key material does not match the dataset keyformat"
            ));
        }
        let root = Self::encryption_root(&status);
        if status.keystatus == "available" {
            remove_keyfile_at(&self.host_root, &root)?;
            return Ok(status);
        }

        let loaded = match &secret {
            KeyMaterial::Raw(key) => {
                let mut keyfile = KeyfileGuard::new(&self.host_root, &root);
                let in_host = keyfile.write(key)?;
                let location = format!("file://{in_host}");
                let result = self
                    .host_exec(
                        ZFS_BIN,
                        &super::dataset::strings(&["load-key", "-L", &location, &root]),
                    )
                    .await;
                match &result {
                    // A successful load must not leave the 0600 keyfile
                    // behind: propagate a failed removal (the guard's
                    // contract) rather than silently keeping key material.
                    Ok(_) => keyfile.remove()?,
                    // On failure, best-effort removal; the load error below is
                    // the actionable one.
                    Err(_) => {
                        let _ = keyfile.remove();
                    }
                }
                result
            }
            KeyMaterial::Passphrase(passphrase) => {
                self.run_with_stdin(
                    ZFS_BIN,
                    &super::dataset::strings(&["load-key", "-L", "prompt", &root]),
                    passphrase_line(passphrase).as_slice(),
                )
                .await
            }
        };
        self.finish_unlock(dataset, loaded).await
    }

    /// Confirm a load-key result by re-reading `keystatus`.
    async fn finish_unlock(
        &self,
        dataset: &str,
        loaded: Result<String, super::runner::RunError>,
    ) -> ZfsResult<super::EncryptionStatus> {
        match loaded {
            Ok(_) => {
                let after = self.encryption_status(dataset).await?;
                if after.keystatus == "available" {
                    Ok(after)
                } else {
                    Err(ZfsError::Other(format!(
                        "the key was loaded but dataset {dataset} still reports keystatus={:?}",
                        after.keystatus
                    )))
                }
            }
            Err(e) => Err(ZfsError::Other(format!(
                "loading the dataset key: {}: {}",
                e.output.trim(),
                e.message
            ))),
        }
    }

    /// Rotate a dataset's key with `zfs change-key`, optionally switching the
    /// key format (FR-ENC-10).
    ///
    /// A raw target key is minted by the caller (the API) and arrives as
    /// [`KeyMaterial::Raw`]; a passphrase target arrives as
    /// [`KeyMaterial::Passphrase`]. The material is fed to `zfs change-key` the
    /// same way as create/unlock: raw over a 0600 tmpfs file, passphrase on
    /// stdin. Only an encryption root can be rotated; a locked dataset must be
    /// unlocked first, and the key must be loaded. Rotation changes the
    /// wrapping key without re-encrypting data.
    pub async fn change_key(
        &self,
        dataset: &str,
        target: KeyMaterial<'_>,
    ) -> ZfsResult<super::EncryptionStatus> {
        validate_dataset_path(dataset)?;
        target.validate()?;
        let status = self.encryption_status(dataset).await?;
        if !status.is_encrypted() {
            return Err(invalid!("dataset {dataset} is not encrypted"));
        }
        // A child that inherits an ancestor's key is not a root: rewrapping it
        // is rejected by ZFS and would confuse the key-custody model.
        let root = Self::encryption_root(&status);
        if root != dataset && !status.encryption_root.is_empty() {
            return Err(invalid!(
                "dataset {dataset} inherits its key from {root}; rotate the encryption root instead"
            ));
        }
        if status.keystatus != "available" {
            return Err(invalid!(
                "dataset {dataset} is locked; unlock it before changing its key"
            ));
        }

        let format = target.key_format().as_zfs_value();
        let _key_guard = self.lock_dataset_mutation(dataset).await;
        let run = match &target {
            KeyMaterial::Raw(key) => {
                let mut keyfile = KeyfileGuard::new(&self.host_root, dataset);
                let in_host = keyfile.write(key)?;
                let location = format!("file://{in_host}");
                let argv = super::dataset::strings(&[
                    "change-key",
                    "-o",
                    &format!("keyformat={format}"),
                    "-o",
                    &format!("keylocation={location}"),
                    dataset,
                ]);
                let result = self.host_exec(ZFS_BIN, &argv).await;
                match &result {
                    // Never leave the 0600 keyfile on tmpfs after a successful
                    // rotation: propagate a failed removal.
                    Ok(_) => keyfile.remove()?,
                    Err(_) => {
                        let _ = keyfile.remove();
                    }
                }
                result
            }
            KeyMaterial::Passphrase(passphrase) => {
                let argv = super::dataset::strings(&[
                    "change-key",
                    "-o",
                    &format!("keyformat={format}"),
                    "-o",
                    "keylocation=prompt",
                    dataset,
                ]);
                self.run_with_stdin(ZFS_BIN, &argv, passphrase_line(passphrase).as_slice())
                    .await
            }
        };
        if let Err(e) = run {
            return Err(ZfsError::Other(format!(
                "changing the dataset key: {}: {}",
                e.output.trim(),
                e.message
            )));
        }

        let after = self.encryption_status(dataset).await?;
        if after.key_format != format {
            return Err(ZfsError::Other(format!(
                "change-key reported success but dataset {dataset} still shows keyformat={:?}",
                after.key_format
            )));
        }
        if after.keystatus != "available" {
            return Err(ZfsError::Other(format!(
                "change-key reported success but dataset {dataset} shows keystatus={:?}",
                after.keystatus
            )));
        }
        Ok(after)
    }

    /// Unload a dataset's key. Refused while the dataset or a descendant is
    /// mounted; repeated lock is idempotent.
    pub async fn lock_dataset(&self, dataset: &str) -> ZfsResult<super::EncryptionStatus> {
        validate_dataset_path(dataset)?;
        let status = self.encryption_status(dataset).await?;
        if !status.is_encrypted() {
            return Err(invalid!("dataset {dataset} is not encrypted"));
        }
        let root = Self::encryption_root(&status);
        if status.keystatus != "available" {
            remove_keyfile_at(&self.host_root, &root)?;
            return Ok(status);
        }
        if status.mounted {
            return Err(invalid!(
                "dataset {dataset} is mounted; stop the shares/apps using it, unmount it, then lock"
            ));
        }

        let mounted = self
            .host_exec(
                ZFS_BIN,
                &super::dataset::strings(&[
                    "get",
                    "-H",
                    "-o",
                    "name,value",
                    "-r",
                    "mounted",
                    &root,
                ]),
            )
            .await
            .map_err(|e| {
                ZfsError::Other(format!(
                    "checking mounted children of {root}: {}: {}",
                    e.output.trim(),
                    e.message
                ))
            })?;
        if mounted
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .any(|(_, value)| value.trim() == "yes")
        {
            return Err(invalid!(
                "dataset {root} has a mounted child; stop the shares/apps using it, unmount it, then lock"
            ));
        }

        self.host_exec(ZFS_BIN, &super::dataset::strings(&["unload-key", &root]))
            .await
            .map_err(|e| {
                ZfsError::Other(format!(
                    "unloading the dataset key: {}: {}",
                    e.output.trim(),
                    e.message
                ))
            })?;
        remove_keyfile_at(&self.host_root, &root)?;
        let after = self.encryption_status(dataset).await?;
        if after.keystatus == "available" {
            return Err(ZfsError::Other(format!(
                "dataset {dataset} still reports keystatus=available after unload-key"
            )));
        }
        Ok(after)
    }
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

    fn key() -> Vec<u8> {
        (1u8..=32).collect()
    }

    #[test]
    fn planner_matches_shared_fixture() {
        for line in include_str!("../../../testdata/dataset_encryption.txt").lines() {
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
    fn raw_and_passphrase_creates_are_both_accepted() {
        let raw = options("encryption=aes-256-gcm;keyformat=raw");
        assert!(validate_create_options(&raw).is_ok());

        let passphrase = options("encryption=on;keyformat=passphrase");
        assert!(validate_create_options(&passphrase).is_ok());
    }

    #[test]
    fn passphrases_are_single_line_and_within_bounds() {
        assert!(validate_passphrase(b"correct horse battery staple").is_ok());
        for bad in [
            b"short".as_slice(),
            b"with\nnewline".as_slice(),
            b"with\rreturn".as_slice(),
            b"with\0nul".as_slice(),
        ] {
            assert!(validate_passphrase(bad).is_err(), "{bad:?}");
        }
        assert!(validate_passphrase(&vec![b'a'; MAX_PASSPHRASE_LEN + 1]).is_err());
    }

    #[test]
    fn passphrase_create_writes_exactly_one_stdin_line() {
        // Non-TTY `zfs` reads one line and does not prompt to confirm, so the
        // pipe must carry exactly `<passphrase>\n` and nothing more.
        let line = passphrase_line(b"correct horse battery staple");
        let bytes = line.as_slice();
        assert_eq!(
            bytes.last(),
            Some(&b'\n'),
            "the line must end in one newline"
        );
        assert_eq!(
            bytes.iter().filter(|b| **b == b'\n').count(),
            1,
            "exactly one newline, never a second confirmation line"
        );
        assert_eq!(&bytes[..bytes.len() - 1], b"correct horse battery staple");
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
            assert!(err.to_string().contains("keylocation"), "{location}: {err}");
        }
    }

    #[test]
    fn raw_keys_must_be_exactly_32_bytes() {
        assert!(validate_raw_key(&key()).is_ok());
        for length in [0, 31, 33, 64] {
            let bytes = vec![7u8; length];
            let err = validate_raw_key(&bytes).unwrap_err();
            assert!(err.to_string().contains("32 bytes"), "{length}: {err}");
        }
    }

    #[test]
    fn keyfile_paths_stay_inside_the_key_directory() {
        assert_eq!(
            keyfile_in_host("tank/media").unwrap(),
            "/run/naslos-keys/tank/media.key"
        );
        for bad in [
            "tank/../etc",
            "tank/..",
            "/tank/media",
            "tank/media@snap",
            "tank\\media",
        ] {
            assert!(keyfile_in_host(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn keyfiles_are_private_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let in_host = write_keyfile_at(dir.path(), "tank/media", &key()).unwrap();
        let path = join_host(dir.path(), &in_host);
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read(&path).unwrap(), key());

        remove_keyfile_at(dir.path(), "tank/media").unwrap();
        assert!(!path.exists());
        // Removing a missing file is idempotent.
        remove_keyfile_at(dir.path(), "tank/media").unwrap();
    }

    #[test]
    fn keyfiles_never_replace_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let in_host = keyfile_in_host("tank/media").unwrap();
        let path = join_host(dir.path(), &in_host);
        std::fs::create_dir_all(&path).unwrap();
        assert!(write_keyfile_at(dir.path(), "tank/media", &key()).is_err());
        assert!(remove_keyfile_at(dir.path(), "tank/media").is_err());
    }

    #[test]
    fn keyfile_guard_removes_the_file_when_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let in_host = keyfile_in_host("tank/media").unwrap();
        let path = join_host(dir.path(), &in_host);
        {
            let mut guard = KeyfileGuard::new(dir.path(), "tank/media");
            guard.write(&key()).unwrap();
            assert!(path.exists());
        }
        assert!(!path.exists(), "Drop must remove the transient keyfile");
    }
}
