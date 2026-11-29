//! Cross-implementation interop: the Rust port must open a chunk sealed by the
//! Go sender and verify its signed manifest. The fixture in `tests/fixtures/`
//! was produced by the Go `buddy` package (see the plan's Execution log); this
//! pins the wire format and the Go-compatible canonical JSON.

use base64::Engine;
use naslos_api::buddy::envelope::{open_chunk, unwrap_dek, validate_manifest_shape, Manifest};

#[test]
fn opens_a_go_sealed_chunk_and_verifies_the_manifest() {
    let raw = include_str!("fixtures/buddy_fixture.json");
    let fixture: serde_json::Value = serde_json::from_str(raw).unwrap();

    let public_key = fixture["publicKey"].as_str().unwrap();
    let kek = base64::engine::general_purpose::STANDARD
        .decode(fixture["kek"].as_str().unwrap())
        .unwrap();
    let chunk = base64::engine::general_purpose::STANDARD
        .decode(fixture["chunk"].as_str().unwrap())
        .unwrap();
    let plaintext = base64::engine::general_purpose::STANDARD
        .decode(fixture["plaintext"].as_str().unwrap())
        .unwrap();

    let manifest: Manifest = serde_json::from_value(fixture["manifest"].clone()).unwrap();

    // The Go-signed manifest must verify with the Go public key.
    manifest
        .verify_signature(public_key)
        .expect("a Go-signed manifest must verify in Rust");

    // The receiver-visible shape must validate.
    validate_manifest_shape(&manifest).expect("manifest shape");

    // Unwrap the per-chain DEK with the KEK, then open the Go-sealed chunk.
    let dek = unwrap_dek(
        &kek,
        &manifest.dek_wrapped,
        &manifest.source,
        &manifest.chain,
    )
    .expect("unwrapping the Go-wrapped DEK");
    let prefix = manifest.stream_prefix_bytes().unwrap();
    let chunk_meta = &manifest.chunks[0];
    let opened = open_chunk(
        &dek,
        &prefix,
        chunk_meta.generation,
        &manifest.source,
        &manifest.chain,
        chunk_meta.index,
        &chunk,
    )
    .expect("opening the Go-sealed chunk");
    assert_eq!(
        opened, plaintext,
        "Rust must decrypt Go's plaintext exactly"
    );

    // The recorded plaintext digest must match.
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(&opened);
    let digest: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(digest, chunk_meta.sha256_plain);
}

/// Fixtures for the `ssh-key` 0.6 -> 0.7 upgrade (RUSTSEC-2026-0620).
///
/// Neither fixture was produced by the `ssh-key` 0.7 code under test:
/// `keygen_ed25519*` came from `ssh-keygen -t ed25519 -N ''`, and
/// `identity_ssh_key_0.6.json` was written by the previous production code path
/// (`buddy::keys::new_identity`, `ssh-key` 0.6.7) from a checkout of the commit
/// before this upgrade.
mod ssh_key_0_7_compat {
    use naslos_api::buddy::keys;
    use ssh_key::{HashAlg, PrivateKey, PublicKey, SshSig};

    const KEYGEN_PUB: &str = include_str!("../testdata/buddy/keygen_ed25519.pub");
    const KEYGEN_PRIV: &str = include_str!("../testdata/buddy/keygen_ed25519");
    const LEGACY_IDENTITY: &str = include_str!("../testdata/buddy/identity_ssh_key_0.6.json");

    fn keygen_fingerprint(pub_line: &str) -> String {
        let out = std::process::Command::new("ssh-keygen")
            .args(["-lf", "/dev/stdin"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                use std::io::Write;
                child
                    .stdin
                    .as_mut()
                    .unwrap()
                    .write_all(pub_line.as_bytes())?;
                child.wait_with_output()
            })
            .expect("ssh-keygen -lf");
        assert!(out.status.success(), "ssh-keygen rejected the key");
        let text = String::from_utf8(out.stdout).unwrap();
        text.split_whitespace().nth(1).unwrap().to_string()
    }

    fn assert_same_fingerprint(pub_line: &str) {
        let parsed = PublicKey::from_openssh(pub_line.trim()).expect("parse public key");
        assert_eq!(
            parsed.fingerprint(HashAlg::Sha256).to_string(),
            keygen_fingerprint(pub_line),
            "ssh-key 0.7 must agree with ssh-keygen -lf"
        );
    }

    #[test]
    fn ssh_keygen_fixture_parses_and_matches_ssh_keygen_fingerprint() {
        assert_same_fingerprint(KEYGEN_PUB);
        let priv_key = PrivateKey::from_openssh(KEYGEN_PRIV).expect("parse ssh-keygen private key");
        assert_eq!(
            priv_key.public_key().to_openssh().unwrap().trim(),
            KEYGEN_PUB.trim(),
            "private key must derive the same public line"
        );
        assert_eq!(
            priv_key.comment().as_str().unwrap(),
            "naslos test-only fixture, NOT a secret"
        );
    }

    #[test]
    fn identity_written_by_ssh_key_0_6_still_loads_and_keeps_its_fingerprint() {
        let id: keys::Identity = serde_json::from_str(LEGACY_IDENTITY).unwrap();
        assert_same_fingerprint(&id.public_key);

        let priv_key = PrivateKey::from_openssh(id.private_key.as_bytes())
            .expect("a 0.6-era OpenSSH identity must parse under 0.7");
        assert_eq!(
            priv_key.public_key().to_openssh().unwrap().trim(),
            id.public_key.trim(),
            "the parsed public line must be unchanged"
        );

        // The API's own accessors must keep working on the old identity.
        assert_eq!(
            id.fingerprint().unwrap(),
            PublicKey::from_openssh(&id.public_key)
                .unwrap()
                .fingerprint(HashAlg::Sha256)
                .to_string()
        );
        assert!(id.sign(b"legacy identity").is_ok());
        let sig = id.sign(b"legacy identity").unwrap();
        keys::verify(&id.public_key, b"legacy identity", &sig).expect("sign/verify round trip");
    }

    #[test]
    fn sshsig_round_trips_with_ssh_keygen() {
        let priv_key = PrivateKey::from_openssh(KEYGEN_PRIV).unwrap();
        let namespace = "naslos-buddy";
        let message = b"naslos sshsig compatibility";
        let sig: SshSig = priv_key.sign(namespace, HashAlg::Sha256, message).unwrap();
        let pem = sig.to_pem(ssh_key::LineEnding::LF).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let msg_path = dir.path().join("message");
        let sig_path = dir.path().join("message.sig");
        let allowed = dir.path().join("allowed_signers");
        std::fs::write(&msg_path, message).unwrap();
        std::fs::write(&sig_path, &pem).unwrap();
        std::fs::write(&allowed, format!("fixture@naslos {}", KEYGEN_PUB.trim())).unwrap();

        let verified = std::process::Command::new("ssh-keygen")
            .args(["-Y", "verify", "-f"])
            .arg(&allowed)
            .args(["-I", "fixture@naslos", "-n", namespace, "-s"])
            .arg(&sig_path)
            .stdin(std::fs::File::open(&msg_path).unwrap())
            .output()
            .expect("ssh-keygen -Y verify");
        assert!(
            verified.status.success(),
            "ssh-keygen must accept our SSHSIG: {}",
            String::from_utf8_lossy(&verified.stderr)
        );

        // And the reverse: ssh-keygen produces a signature our crate verifies.
        let priv_path = dir.path().join("id_ed25519");
        std::fs::write(&priv_path, KEYGEN_PRIV).unwrap();
        std::fs::set_permissions(
            &priv_path,
            std::os::unix::fs::PermissionsExt::from_mode(0o600),
        )
        .unwrap();
        let signed = std::process::Command::new("ssh-keygen")
            .args(["-Y", "sign", "-f"])
            .arg(&priv_path)
            .args(["-n", namespace])
            .arg(&msg_path)
            .output()
            .expect("ssh-keygen -Y sign");
        assert!(
            signed.status.success(),
            "ssh-keygen -Y sign failed: {}",
            String::from_utf8_lossy(&signed.stderr)
        );
        // `ssh-keygen -Y sign <file>` writes `<file>.sig` in place.
        let their_sig = std::fs::read(dir.path().join("message.sig")).unwrap();
        let parsed = SshSig::from_pem(&their_sig).expect("parse ssh-keygen signature");
        PublicKey::from_openssh(KEYGEN_PUB.trim())
            .unwrap()
            .verify(namespace, message, &parsed)
            .expect("ssh-key 0.7 must verify an ssh-keygen signature");
    }
}
