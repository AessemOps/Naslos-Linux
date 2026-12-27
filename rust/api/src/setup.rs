//! Guided storage setup: consent-token signing (FR-SETUP).
//!
//! `POST /api/setup/plan` mints a consent token for each proposed plan. The
//! token is an HMAC-SHA256 over the canonical plan payload (strategy, pool
//! names, topologies and the exact disk devices, serials and sizes). The key is
//! generated per process with `getrandom` and never leaves the server, so a
//! client cannot forge a plan it was not offered, swap disks, or change a disk
//! serial between plan and apply. A restart invalidates outstanding tokens;
//! that is safe (the operator re-runs the planner) and avoids storing another
//! key on disk.
//!
//! The HMAC is implemented directly over the existing `sha2` dependency with
//! RFC 2104 padding and compared in constant time via `subtle`, so no new
//! crate (and no CREDITS entry) is introduced.

use base64::Engine;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

pub const CONSENT_TOKEN_VERSION: u32 = 1;
/// Consent tokens are single-purpose and short-lived: a plan/import token
/// expires after 15 minutes so an old token cannot be replayed much later even
/// if the node's disks are unchanged (FR-SETUP-02/04).
pub const CONSENT_TOKEN_TTL_SECONDS: i64 = 15 * 60;
const HMAC_BLOCK: usize = 64;

/// The canonical plan a consent token binds. Every plan field is deterministic
/// (ordered vectors) so recomputing the current plan produces the same payload
/// byte-for-byte; `issuedAt` is the one timestamp and comparison helpers mask
/// it (after `ConsentSigner::verify` has enforced the 15-minute expiry).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ConsentPayload {
    pub version: u32,
    /// `"create"` or `"import"`.
    pub action: String,
    /// The strategy id for a create plan (`most-space`, `balanced`,
    /// `most-protection`); empty for an import.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub plan: String,
    /// The requested base pool name for a create plan; empty for an import.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pool_name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pools: Vec<ConsentPool>,
    /// True when the plan was computed to replace existing active pools.
    #[serde(default, skip_serializing_if = "is_false")]
    pub start_fresh: bool,
    /// The exact active pools bound into a create plan: sorted by name, with
    /// their topology and member disks/serials. A start-fresh apply may only
    /// destroy the pools listed here, and an apply with any other active-pool
    /// set (a pool appeared, vanished or changed membership) is refused.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub existing_pools: Vec<ConsentPool>,
    /// Unix seconds when the planner minted the token.
    pub issued_at: i64,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ConsentPool {
    pub name: String,
    pub topology: String,
    pub kind: String,
    pub usable_bytes: u64,
    pub tolerated_failures: u8,
    pub disks: Vec<ConsentDisk>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ConsentDisk {
    pub device: String,
    pub serial: String,
    pub size: u64,
}

/// A per-process HMAC key. Keep it in `AppState`; never log or return it.
pub struct ConsentSigner {
    key: [u8; 32],
}

impl ConsentSigner {
    /// Production constructor: 32 random bytes from the OS RNG.
    pub fn new() -> Result<Self, String> {
        let mut key = [0u8; 32];
        getrandom::fill(&mut key).map_err(|e| format!("generating the setup consent key: {e}"))?;
        Ok(Self { key })
    }

    /// Test constructor with a fixed key (never used by the server binary).
    #[doc(hidden)]
    pub fn for_test() -> Self {
        Self { key: [0x5au8; 32] }
    }

    /// Sign the canonical payload: `base64url(payload).base64url(hmac)`.
    pub fn sign(&self, payload: &ConsentPayload) -> Result<String, String> {
        let bytes = serde_json::to_vec(payload)
            .map_err(|e| format!("encoding the consent payload: {e}"))?;
        let mac = hmac_sha256(&self.key, &bytes);
        let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        Ok(format!("{}.{}", engine.encode(&bytes), engine.encode(mac)))
    }

    /// Verify the token and return the bound payload. Any format, decoding or
    /// signature failure is a single `Err` (the caller answers 400); a valid
    /// token whose payload differs from the current plan is the caller's 409.
    pub fn verify(&self, token: &str) -> Result<ConsentPayload, String> {
        let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let token = token.trim();
        let (payload_part, sig_part) = token
            .split_once('.')
            .ok_or_else(|| "the consent token is malformed".to_string())?;
        if payload_part.is_empty() || sig_part.is_empty() || sig_part.contains('.') {
            return Err("the consent token is malformed".to_string());
        }
        let payload_bytes = engine
            .decode(payload_part)
            .map_err(|_| "the consent token is malformed".to_string())?;
        let actual = engine
            .decode(sig_part)
            .map_err(|_| "the consent token is malformed".to_string())?;
        if actual.len() != 32 {
            return Err("the consent token is invalid".to_string());
        }
        let expected = hmac_sha256(&self.key, &payload_bytes);
        if !bool::from(expected.as_slice().ct_eq(actual.as_slice())) {
            return Err("the consent token is invalid".to_string());
        }
        let payload: ConsentPayload = serde_json::from_slice(&payload_bytes)
            .map_err(|_| "the consent token payload is invalid".to_string())?;
        if payload.version != CONSENT_TOKEN_VERSION {
            return Err("the consent token version is not supported".to_string());
        }
        let now = Utc::now().timestamp();
        if payload.issued_at <= 0 {
            return Err("the consent token has no issue time".to_string());
        }
        if payload.issued_at > now.saturating_add(60) {
            return Err("the consent token issue time is in the future".to_string());
        }
        if now.saturating_sub(payload.issued_at) > CONSENT_TOKEN_TTL_SECONDS {
            return Err("the consent token has expired; re-run POST /api/setup/plan".to_string());
        }
        Ok(payload)
    }
}

/// RFC 2104 HMAC-SHA256 over `sha2::Sha256`.
fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block = [0u8; HMAC_BLOCK];
    if key.len() > HMAC_BLOCK {
        let mut hasher = Sha256::new();
        hasher.update(key);
        let digest = hasher.finalize();
        block[..32].copy_from_slice(&digest);
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner_pad = [0x36u8; HMAC_BLOCK];
    let mut outer_pad = [0x5cu8; HMAC_BLOCK];
    for index in 0..HMAC_BLOCK {
        inner_pad[index] ^= block[index];
        outer_pad[index] ^= block[index];
    }
    let mut inner = Sha256::new();
    inner.update(inner_pad);
    inner.update(message);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(outer_pad);
    outer.update(inner_digest);
    let outer_digest = outer.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&outer_digest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload() -> ConsentPayload {
        ConsentPayload {
            version: CONSENT_TOKEN_VERSION,
            action: "create".to_string(),
            plan: "balanced".to_string(),
            pool_name: "tank".to_string(),
            pools: vec![ConsentPool {
                name: "tank".to_string(),
                topology: "mirror".to_string(),
                kind: "HDD".to_string(),
                usable_bytes: 4_000_000_000_000,
                tolerated_failures: 1,
                disks: vec![
                    ConsentDisk {
                        device: "/dev/sda".to_string(),
                        serial: "SER-A".to_string(),
                        size: 4_000_000_000_000,
                    },
                    ConsentDisk {
                        device: "/dev/sdb".to_string(),
                        serial: "SER-B".to_string(),
                        size: 4_000_000_000_000,
                    },
                ],
            }],
            start_fresh: false,
            existing_pools: Vec::new(),
            issued_at: Utc::now().timestamp(),
        }
    }

    #[test]
    fn hmac_matches_rfc_4231_case_2() {
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        let hex: String = mac.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn sign_and_verify_round_trip() {
        let signer = ConsentSigner::for_test();
        let token = signer.sign(&payload()).unwrap();
        assert_eq!(signer.verify(&token).unwrap(), payload());
    }

    #[test]
    fn changing_a_plan_pool_or_serial_changes_the_signature() {
        let signer = ConsentSigner::for_test();
        let original = signer.sign(&payload()).unwrap();
        let mut changed = payload();
        changed.plan = "most-space".to_string();
        assert_ne!(signer.sign(&changed).unwrap(), original);
        let mut changed = payload();
        changed.pools[0].disks[0].serial = "SER-C".to_string();
        assert_ne!(signer.sign(&changed).unwrap(), original);
        let mut changed = payload();
        changed.pools[0].topology = "raidz1".to_string();
        assert_ne!(signer.sign(&changed).unwrap(), original);
        let mut changed = payload();
        changed.start_fresh = true;
        assert_ne!(signer.sign(&changed).unwrap(), original);
        let mut changed = payload();
        changed.existing_pools = vec![ConsentPool {
            name: "Data".to_string(),
            topology: "mirror".to_string(),
            kind: String::new(),
            usable_bytes: 0,
            tolerated_failures: 0,
            disks: vec![ConsentDisk {
                device: "/dev/sdd".to_string(),
                serial: "D1".to_string(),
                size: 4_000_000_000_000,
            }],
        }];
        assert_ne!(signer.sign(&changed).unwrap(), original);
    }

    #[test]
    fn an_expired_or_future_token_is_rejected() {
        let signer = ConsentSigner::for_test();
        let mut old = payload();
        old.issued_at = Utc::now().timestamp() - CONSENT_TOKEN_TTL_SECONDS - 1;
        let token = signer.sign(&old).unwrap();
        let err = signer.verify(&token).unwrap_err();
        assert!(err.contains("expired"), "{err}");

        let mut future = payload();
        future.issued_at = Utc::now().timestamp() + 120;
        let token = signer.sign(&future).unwrap();
        assert!(signer.verify(&token).is_err());
    }

    #[test]
    fn tampering_or_a_different_key_is_rejected() {
        let signer = ConsentSigner::for_test();
        let token = signer.sign(&payload()).unwrap();
        let (payload_part, sig_part) = token.split_once('.').unwrap();
        let mut tampered = payload_part.to_string();
        let last = tampered.pop().unwrap();
        tampered.push(if last == 'A' { 'B' } else { 'A' });
        let tampered = format!("{tampered}.{sig_part}");
        assert!(signer.verify(&tampered).is_err());

        let mut other = ConsentSigner::new().unwrap();
        other.key[0] ^= 0xff;
        assert!(other.verify(&token).is_err());

        assert!(signer.verify("not-a-token").is_err());
        assert!(signer.verify("").is_err());
    }
}
