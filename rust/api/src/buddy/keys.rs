//! Buddy identity keys (port of `api/internal/buddy/keys.go`).
//!
//! Ed25519 in OpenSSH form, so operators can use `ssh-keygen -t ed25519` and
//! paste an authorized_keys line. The sender holds the private key + the KEK;
//! the receiver holds only the public key.

use base64::Engine;
use chrono::{DateTime, Utc};
use ed25519_dalek::{Signer, SigningKey, Verifier, VerifyingKey};
use ssh_key::private::{Ed25519Keypair, KeypairData};
use ssh_key::{HashAlg, LineEnding, PrivateKey, PublicKey};

/// The on-disk identity format version.
pub const IDENTITY_VERSION: i32 = 1;

/// The environment variable that overrides the KEK in the identity file.
pub const ENV_KEK: &str = "BUDDY_KEK";
/// Path to a mounted Secret file supplying the KEK (preferred over `BUDDY_KEK`
/// so the raw key never appears in `/proc/1/environ`).
pub const ENV_KEK_FILE: &str = "BUDDY_KEK_FILE";

/// The local instance's key material.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Identity {
    pub version: i32,
    #[serde(default)]
    pub name: String,
    #[serde(rename = "publicKey")]
    pub public_key: String,
    #[serde(rename = "privateKey")]
    pub private_key: String,
    /// Empty when `BUDDY_KEK` supplies the key (PF-M14): the KEK must not be
    /// persisted beside the identity private key.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kek: String,
    #[serde(rename = "createdAt")]
    pub created_at: DateTime<Utc>,
}

/// Read the externally supplied KEK from `BUDDY_KEK_FILE` (preferred) or
/// `BUDDY_KEK`. A missing `BUDDY_KEK_FILE` (`NotFound`) is treated as absent
/// because the Secret volume is mounted `optional: true`; any other I/O error
/// fails closed.
fn read_external_kek(
    file_path: Option<&str>,
    env_val: Option<&str>,
) -> Result<Option<String>, String> {
    if let Some(path) = file_path.map(str::trim).filter(|p| !p.is_empty()) {
        match std::fs::read_to_string(path) {
            Ok(contents) => {
                let trimmed = contents.trim();
                if !trimmed.is_empty() {
                    return Ok(Some(trimmed.to_string()));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("reading {ENV_KEK_FILE} ({path}): {e}")),
        }
    }
    if let Some(raw) = env_val.map(str::trim).filter(|v| !v.is_empty()) {
        return Ok(Some(raw.to_string()));
    }
    Ok(None)
}

fn configured_kek() -> Result<Option<String>, String> {
    let file = std::env::var(ENV_KEK_FILE).ok();
    let env = std::env::var(ENV_KEK).ok();
    read_external_kek(file.as_deref(), env.as_deref())
}

/// Generate a fresh Ed25519 keypair and (unless an external KEK is supplied)
/// a random KEK. Fails closed if `BUDDY_KEK_FILE` is set and unreadable.
pub fn new_identity(name: &str) -> Result<Identity, String> {
    let file = std::env::var(ENV_KEK_FILE).ok();
    let env = std::env::var(ENV_KEK).ok();
    new_identity_with_external_kek(name, file.as_deref(), env.as_deref())
}

fn new_identity_with_external_kek(
    name: &str,
    file_path: Option<&str>,
    env_val: Option<&str>,
) -> Result<Identity, String> {
    let external = read_external_kek(file_path, env_val)?.is_some();
    new_identity_with_env(name, external)
}

fn new_identity_with_env(name: &str, env_kek: bool) -> Result<Identity, String> {
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(|e| format!("generating signing key: {e}"))?;
    let ed = ssh_key::private::Ed25519PrivateKey::from_bytes(&seed);
    let priv_key = PrivateKey::new(
        KeypairData::Ed25519(Ed25519Keypair {
            public: ed.clone().into(),
            private: ed,
        }),
        format!("naslos-buddy {name}"),
    )
    .map_err(|e| format!("encoding private key: {e}"))?;
    let private_pem = priv_key
        .to_openssh(LineEnding::LF)
        .map_err(|e| format!("encoding private key: {e}"))?
        .to_string();
    let public_line = priv_key
        .public_key()
        .to_openssh()
        .map_err(|e| format!("encoding public key: {e}"))?;

    let kek = if env_kek {
        String::new()
    } else {
        let mut kek = [0u8; 32];
        getrandom::fill(&mut kek).map_err(|e| format!("generating key encryption key: {e}"))?;
        base64::engine::general_purpose::STANDARD.encode(kek)
    };

    Ok(Identity {
        version: IDENTITY_VERSION,
        name: name.to_string(),
        public_key: public_line.trim().to_string(),
        private_key: private_pem,
        kek,
        created_at: Utc::now(),
    })
}

/// Reconcile the KEK persisted in the identity file with `BUDDY_KEK`.
///
/// Returns `true` when the environment supplies the *same* key, in which case
/// the at-rest copy may be dropped (PF-M14). A different key is a hard error:
/// clearing the stored KEK would make every previously received chunk
/// undecryptable and the receiver would silently start a new key lineage
/// (R-013). The file is never modified on a mismatch.
fn reconcile_kek(path: &str, stored: &str, env: Option<&str>) -> Result<bool, String> {
    let Some(env) = env.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(false);
    };
    if stored.trim().is_empty() {
        return Ok(false);
    }
    if decode_kek(stored)? != decode_kek(env)? {
        return Err(format!(
            "refusing to load identity {path}: {ENV_KEK} does not match the KEK stored in the identity file. \
             Nothing was deleted. Back up buddy-identity.json and the KEK Secret first, then either unset \
             {ENV_KEK} to keep using the file KEK or migrate the file KEK into the Secret with buddy.kekImport \
             (see docs/buddy-backup.md, \"KEK backup and migration\")"
        ));
    }
    Ok(true)
}

fn decode_kek(source: &str) -> Result<Vec<u8>, String> {
    let kek = base64::engine::general_purpose::STANDARD
        .decode(source.trim())
        .map_err(|e| format!("decoding kek: {e}"))?;
    if kek.len() != 32 {
        return Err(format!("kek must be 32 bytes, got {}", kek.len()));
    }
    Ok(kek)
}

/// Read an identity file. When `BUDDY_KEK` is set and equals the persisted
/// `kek`, the field is removed and the file rewritten (PF-M14), so at-rest
/// copies stop yielding the key that unwraps every backup. A different
/// `BUDDY_KEK` fails closed (R-013).
pub fn load_identity(path: &str) -> Result<Identity, String> {
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    let mut id: Identity =
        serde_json::from_slice(&data).map_err(|e| format!("parsing identity {path}: {e}"))?;
    if id.private_key.is_empty() || id.public_key.is_empty() {
        return Err(format!("identity {path} is incomplete"));
    }
    let env = configured_kek()?;
    if reconcile_kek(path, &id.kek, env.as_deref())? {
        id.kek.clear();
        id.save(path)?;
    }
    Ok(id)
}

impl Identity {
    /// Write the identity with owner-only permissions (0600), atomically.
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
        let tmp = tempfile::Builder::new()
            .prefix(".identity-")
            .suffix(".tmp")
            .tempfile_in(&dir)
            .map_err(|e| e.to_string())?;
        {
            use std::io::Write;
            let mut f = tmp.as_file().try_clone().map_err(|e| e.to_string())?;
            f.write_all(&data).map_err(|e| e.to_string())?;
            f.sync_all().map_err(|e| e.to_string())?;
        }
        let tmp_path = tmp.into_temp_path();
        std::fs::set_permissions(
            &tmp_path,
            std::os::unix::fs::PermissionsExt::from_mode(0o600),
        )
        .map_err(|e| e.to_string())?;
        std::fs::rename(&tmp_path, path).map_err(|e| e.to_string())
    }

    /// The decoded Ed25519 signing key.
    pub fn signing_key(&self) -> Result<SigningKey, String> {
        let key = PrivateKey::from_openssh(self.private_key.as_bytes())
            .map_err(|e| format!("parsing private key: {e}"))?;
        match key.key_data() {
            KeypairData::Ed25519(kp) => Ok(SigningKey::from_bytes(kp.private.as_ref())),
            _ => Err("unsupported key type: buddy keys are Ed25519".to_string()),
        }
    }

    /// The raw Ed25519 signature of `msg`.
    pub fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, String> {
        Ok(self.signing_key()?.sign(msg).to_bytes().to_vec())
    }

    /// The identity's key id (ssh-style `SHA256:…`).
    pub fn fingerprint(&self) -> Result<String, String> {
        let pub_key = PublicKey::from_openssh(self.public_key.trim())
            .map_err(|e| format!("parsing public key: {e}"))?;
        Ok(pub_key.fingerprint(HashAlg::Sha256).to_string())
    }

    /// Decode the KEK (`BUDDY_KEK_FILE` or env `BUDDY_KEK` takes precedence).
    pub fn kek_bytes(&self) -> Result<Vec<u8>, String> {
        let mut source = self.kek.trim().to_string();
        if let Some(ext) = configured_kek()? {
            source = ext;
        }
        if source.is_empty() {
            return Err(format!(
                "no KEK: set {ENV_KEK_FILE}/{ENV_KEK} (recommended) or restore the identity file's kek field"
            ));
        }
        decode_kek(&source)
    }
}

/// Parse an authorized_keys line into the Ed25519 public key plus fingerprint.
pub fn public_key_of(line: &str) -> Result<(VerifyingKey, String), String> {
    let pub_key =
        PublicKey::from_openssh(line.trim()).map_err(|e| format!("parsing authorized key: {e}"))?;
    let ed = pub_key
        .key_data()
        .ed25519()
        .ok_or_else(|| "unsupported key type: buddy keys are Ed25519".to_string())?;
    let bytes: [u8; 32] = ed.0;
    let verifying = VerifyingKey::from_bytes(&bytes)
        .map_err(|e| format!("unsupported key type: buddy keys are Ed25519 ({e})"))?;
    Ok((verifying, pub_key.fingerprint(HashAlg::Sha256).to_string()))
}

/// Verify a signature made by the holder of the given authorized key.
pub fn verify(authorized_key: &str, msg: &[u8], signature: &[u8]) -> Result<(), String> {
    let (verifying, _) = public_key_of(authorized_key)?;
    if signature.len() != 64 {
        return Err(format!(
            "signature must be 64 bytes, got {}",
            signature.len()
        ));
    }
    let sig_bytes: [u8; 64] = signature
        .try_into()
        .map_err(|_| "signature must be 64 bytes".to_string())?;
    let sig = ed25519_dalek::Signature::from_bytes(&sig_bytes);
    verifying
        .verify(msg, &sig)
        .map_err(|_| "signature verification failed".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_sign_verify_round_trip() {
        let id = new_identity("naslos-a").unwrap();
        assert!(id.fingerprint().unwrap().starts_with("SHA256:"));
        let msg = b"hello";
        let sig = id.sign(msg).unwrap();
        verify(&id.public_key, msg, &sig).unwrap();
        assert!(verify(&id.public_key, b"other", &sig).is_err());
    }

    #[test]
    fn kek_is_32_bytes() {
        let id = new_identity_with_env("x", false).unwrap();
        assert_eq!(id.kek_bytes().unwrap().len(), 32);
    }

    #[test]
    fn new_identity_keeps_the_kek_out_of_the_file_when_env_supplies_it() {
        let id = new_identity_with_env("naslos-a", true).unwrap();
        assert!(id.kek.is_empty());
        let json = serde_json::to_string(&id).unwrap();
        assert!(!json.contains("kek"), "kek must not be serialized: {json}");
    }

    #[test]
    fn a_mismatched_env_kek_fails_closed_without_touching_the_file() {
        let file_kek = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
        let other = base64::engine::general_purpose::STANDARD.encode([9u8; 32]);
        let err = reconcile_kek("/data/buddy-identity.json", &file_kek, Some(&other)).unwrap_err();
        assert!(err.contains("does not match"), "{err}");
        assert!(err.contains("Nothing was deleted"), "{err}");
        assert!(reconcile_kek("/data/buddy-identity.json", &file_kek, Some(&file_kek)).unwrap());
        assert!(!reconcile_kek("/data/buddy-identity.json", &file_kek, None).unwrap());
        assert!(!reconcile_kek("/data/buddy-identity.json", "", Some(&other)).unwrap());
    }

    #[test]
    fn new_identity_persists_a_kek_without_the_env() {
        let id = new_identity_with_env("naslos-a", false).unwrap();
        assert!(!id.kek.is_empty());
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(&id.kek)
                .unwrap()
                .len(),
            32
        );
    }

    #[test]
    fn read_external_kek_prefers_file_falls_back_when_missing_and_fails_on_dir_error() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("kek");
        let file_kek = base64::engine::general_purpose::STANDARD.encode([3u8; 32]);
        let env_kek = base64::engine::general_purpose::STANDARD.encode([5u8; 32]);
        std::fs::write(&file, format!("{file_kek}\n")).unwrap();

        assert_eq!(
            read_external_kek(Some(&file.display().to_string()), Some(&env_kek)).unwrap(),
            Some(file_kek)
        );
        let missing = dir.path().join("absent");
        assert_eq!(
            read_external_kek(Some(&missing.display().to_string()), Some(&env_kek)).unwrap(),
            Some(env_kek)
        );
        assert_eq!(
            read_external_kek(Some(&missing.display().to_string()), None).unwrap(),
            None
        );
        // Reading a directory is not NotFound and must fail closed.
        let dir_str = dir.path().display().to_string();
        assert!(read_external_kek(Some(&dir_str), None).is_err());

        // `new_identity` must also fail closed when BUDDY_KEK_FILE is unreadable
        // rather than silently falling back to a generated file KEK.
        assert!(
            new_identity_with_external_kek("unreadable-kek-test", Some(&dir_str), None).is_err(),
            "unreadable BUDDY_KEK_FILE must fail new_identity"
        );
    }
}
