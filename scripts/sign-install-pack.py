#!/usr/bin/env python3
"""Ed25519 signing and verification for Naslos install packs.

Matches the detached signature contract verified by `naslos-upgrade` /
`naslos-api` (`rust/api/src/upgrade/mod.rs::verify_pack_signature`) and
`Naslos-Installer`:
  - Public key: 32-byte raw Ed25519 key encoded as base64 (or hex).
  - Private key: 32-byte raw Ed25519 seed encoded as base64/hex, or a
    PKCS#8 PEM Ed25519 private key.
  - Signature: 64-byte raw Ed25519 signature over the exact `.tar.gz` bytes,
    encoded as standard base64 with a trailing newline.

Uses only the Python standard library and the system `openssl` CLI (OpenSSL 3+).
"""

from __future__ import annotations

import argparse
import base64
import binascii
import os
import secrets
import stat
import subprocess
import sys
import tempfile

# Fixed ASN.1 DER prefixes for RFC 8410 Ed25519 keys.
ED25519_PKCS8_PREFIX = bytes.fromhex("302e020100300506032b657004220420")
ED25519_SPKI_PREFIX = bytes.fromhex("302a300506032b6570032100")


def decode_material(text: str, expected_len: int, label: str) -> bytes:
    trimmed = text.strip()
    if not trimmed:
        raise ValueError(f"{label} is empty")
    raw: bytes | None = None
    try:
        raw = base64.b64decode(trimmed, validate=True)
    except (binascii.Error, ValueError):
        raw = None
    if raw is None or len(raw) != expected_len:
        if len(trimmed) == expected_len * 2 and all(
            c in "0123456789abcdefABCDEF" for c in trimmed
        ):
            raw = bytes.fromhex(trimmed)
        elif raw is None:
            raise ValueError(f"{label} is neither valid base64 nor valid hex")
    if len(raw) != expected_len:
        raise ValueError(
            f"{label} must decode to {expected_len} bytes (got {len(raw)})"
        )
    return raw


def private_key_to_der(raw_text: str) -> bytes:
    trimmed = raw_text.strip()
    if not trimmed:
        raise ValueError("private signing key is empty")
    if "-----BEGIN" in trimmed:
        res = subprocess.run(
            ["openssl", "pkey", "-inform", "PEM", "-outform", "DER"],
            input=(trimmed + "\n").encode("utf-8"),
            capture_output=True,
            check=False,
        )
        if res.returncode != 0:
            raise ValueError(
                f"invalid PEM private key: {res.stderr.decode('utf-8', 'replace').strip()}"
            )
        der = res.stdout
        if len(der) != len(ED25519_PKCS8_PREFIX) + 32 or not der.startswith(
            ED25519_PKCS8_PREFIX
        ):
            raise ValueError("PEM private key is not a raw PKCS#8 Ed25519 key")
        return der
    seed = decode_material(trimmed, 32, "private signing key")
    return ED25519_PKCS8_PREFIX + seed


def derive_pubkey_bytes(priv_der: bytes) -> bytes:
    res = subprocess.run(
        ["openssl", "pkey", "-inform", "DER", "-pubout", "-outform", "DER"],
        input=priv_der,
        capture_output=True,
        check=False,
    )
    if res.returncode != 0:
        raise ValueError(
            f"failed to derive Ed25519 public key: {res.stderr.decode('utf-8', 'replace').strip()}"
        )
    spki = res.stdout
    if len(spki) != len(ED25519_SPKI_PREFIX) + 32 or not spki.startswith(
        ED25519_SPKI_PREFIX
    ):
        raise ValueError("derived public key is not a valid Ed25519 SPKI key")
    return spki[len(ED25519_SPKI_PREFIX) :]


def write_secret_temp(dirpath: str, name: str, data: bytes) -> str:
    path = os.path.join(dirpath, name)
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        os.write(fd, data)
    finally:
        os.close(fd)
    os.chmod(path, stat.S_IRUSR | stat.S_IWUSR)
    return path


def sign_pack(priv_der: bytes, pack_path: str, sig_path: str) -> bytes:
    if not os.path.isfile(pack_path):
        raise FileNotFoundError(f"pack file not found: {pack_path}")
    with tempfile.TemporaryDirectory(prefix="naslos-pack-sign-") as tmp:
        key_file = write_secret_temp(tmp, "key.der", priv_der)
        sig_bin = os.path.join(tmp, "pack.sig.bin")
        res = subprocess.run(
            [
                "openssl",
                "pkeyutl",
                "-sign",
                "-inkey",
                key_file,
                "-keyform",
                "DER",
                "-rawin",
                "-in",
                pack_path,
                "-out",
                sig_bin,
            ],
            capture_output=True,
            check=False,
        )
        if res.returncode != 0:
            raise RuntimeError(
                f"openssl signing failed: {res.stderr.decode('utf-8', 'replace').strip()}"
            )
        with open(sig_bin, "rb") as fh:
            sig_bytes = fh.read()
        if len(sig_bytes) != 64:
            raise RuntimeError(
                f"unexpected Ed25519 signature length: {len(sig_bytes)} (want 64)"
            )
    sig_b64 = base64.b64encode(sig_bytes).decode("ascii") + "\n"
    with open(sig_path, "w", encoding="utf-8") as fh:
        fh.write(sig_b64)
    return sig_bytes


def verify_pack(pubkey_text: str, pack_path: str, sig_path: str) -> None:
    if not os.path.isfile(pack_path):
        raise FileNotFoundError(f"pack file not found: {pack_path}")
    if not os.path.isfile(sig_path):
        raise FileNotFoundError(f"signature file not found: {sig_path}")
    pub_bytes = decode_material(pubkey_text, 32, "pack public key")
    with open(sig_path, "r", encoding="utf-8") as fh:
        sig_text = fh.read()
    sig_bytes = decode_material(sig_text, 64, "pack signature")
    spki = ED25519_SPKI_PREFIX + pub_bytes
    with tempfile.TemporaryDirectory(prefix="naslos-pack-verify-") as tmp:
        pub_file = write_secret_temp(tmp, "pub.der", spki)
        sig_file = write_secret_temp(tmp, "pack.sig.bin", sig_bytes)
        res = subprocess.run(
            [
                "openssl",
                "pkeyutl",
                "-verify",
                "-pubin",
                "-inkey",
                pub_file,
                "-keyform",
                "DER",
                "-rawin",
                "-in",
                pack_path,
                "-sigfile",
                sig_file,
            ],
            capture_output=True,
            check=False,
        )
        if res.returncode != 0:
            detail = (
                res.stderr.decode("utf-8", "replace").strip()
                or res.stdout.decode("utf-8", "replace").strip()
            )
            raise ValueError(f"pack signature verification failed: {detail}")


def read_key_from_args(key_env: str | None, key_file: str | None) -> str:
    if key_env:
        val = os.environ.get(key_env, "")
        if not val.strip():
            raise ValueError(f"environment variable {key_env} is empty or unset")
        return val
    if key_file:
        with open(key_file, "r", encoding="utf-8") as fh:
            return fh.read()
    raise ValueError("specify --key-env or --key-file")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="cmd", required=True)

    sub.add_parser("keygen", help="generate a fresh Ed25519 keypair (base64)")

    p_pub = sub.add_parser("pubkey", help="print the base64 32-byte public key")
    p_pub.add_argument("--key-env", help="env var holding the private key")
    p_pub.add_argument("--key-file", help="file holding the private key")

    p_sign = sub.add_parser("sign", help="sign a pack tarball and write <pack>.sig")
    p_sign.add_argument("--key-env", help="env var holding the private key")
    p_sign.add_argument("--key-file", help="file holding the private key")
    p_sign.add_argument(
        "--expected-pubkey",
        default="",
        help="fail if the derived public key does not match this base64/hex key",
    )
    p_sign.add_argument("pack", help="path to naslos-install-pack-<ver>.tar.gz")
    p_sign.add_argument(
        "output",
        nargs="?",
        default="",
        help="output signature path (default: <pack>.sig)",
    )

    p_ver = sub.add_parser("verify", help="verify a detached <pack>.sig")
    p_ver.add_argument("--pubkey", required=True, help="base64 or hex 32-byte public key")
    p_ver.add_argument("pack", help="path to naslos-install-pack-<ver>.tar.gz")
    p_ver.add_argument("signature", help="path to <pack>.sig")

    args = parser.parse_args()
    try:
        if args.cmd == "keygen":
            seed = secrets.token_bytes(32)
            pub = derive_pubkey_bytes(ED25519_PKCS8_PREFIX + seed)
            print(f"PACK_SIGNING_KEY={base64.b64encode(seed).decode('ascii')}")
            print(f"PACK_PUBKEY={base64.b64encode(pub).decode('ascii')}")
            return 0

        if args.cmd == "pubkey":
            priv_der = private_key_to_der(read_key_from_args(args.key_env, args.key_file))
            pub = derive_pubkey_bytes(priv_der)
            print(base64.b64encode(pub).decode("ascii"))
            return 0

        if args.cmd == "sign":
            priv_der = private_key_to_der(read_key_from_args(args.key_env, args.key_file))
            pub_bytes = derive_pubkey_bytes(priv_der)
            pub_b64 = base64.b64encode(pub_bytes).decode("ascii")
            if args.expected_pubkey.strip():
                expected = decode_material(
                    args.expected_pubkey, 32, "expected pack public key"
                )
                if expected != pub_bytes:
                    raise ValueError(
                        "derived public key does not match --expected-pubkey "
                        f"(derived={pub_b64})"
                    )
            sig_path = args.output or f"{args.pack}.sig"
            sign_pack(priv_der, args.pack, sig_path)
            verify_pack(pub_b64, args.pack, sig_path)
            print(f"signed {args.pack} -> {sig_path} (pubkey={pub_b64})")
            return 0

        if args.cmd == "verify":
            verify_pack(args.pubkey, args.pack, args.signature)
            print(f"verified {args.pack} against {args.signature}")
            return 0
    except Exception as exc:
        print(f"sign-install-pack: {exc}", file=sys.stderr)
        return 1
    return 1


if __name__ == "__main__":
    sys.exit(main())
