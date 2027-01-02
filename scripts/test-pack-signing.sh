#!/usr/bin/env bash
# Self-test for scripts/sign-install-pack.py: keygen, sign, verify, mismatch
# refusal, and tamper detection. Runs without network or extra pip packages.
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
signer="$root/scripts/sign-install-pack.py"

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# Generate an ephemeral Ed25519 keypair.
keygen_out=$("$signer" keygen)
priv_b64=$(printf '%s\n' "$keygen_out" | sed -n 's/^PACK_SIGNING_KEY=//p')
pub_b64=$(printf '%s\n' "$keygen_out" | sed -n 's/^PACK_PUBKEY=//p')
[ -n "$priv_b64" ] && [ -n "$pub_b64" ]

# Derived pubkey matches keygen output.
derived=$(PACK_SIGNING_KEY="$priv_b64" "$signer" pubkey --key-env PACK_SIGNING_KEY)
[ "$derived" = "$pub_b64" ]

# Sign a sample pack and verify it.
pack="$tmp/naslos-install-pack-0.0.0-test.tar.gz"
printf 'naslos-pack-test-bytes-%s\n' "$$" > "$pack"
PACK_SIGNING_KEY="$priv_b64" "$signer" sign \
  --key-env PACK_SIGNING_KEY \
  --expected-pubkey "$pub_b64" \
  "$pack" >/dev/null
[ -f "$pack.sig" ]
"$signer" verify --pubkey "$pub_b64" "$pack" "$pack.sig" >/dev/null

# Wrong expected pubkey fails closed.
other_pub=$("$signer" keygen | sed -n 's/^PACK_PUBKEY=//p')
if PACK_SIGNING_KEY="$priv_b64" "$signer" sign \
    --key-env PACK_SIGNING_KEY \
    --expected-pubkey "$other_pub" \
    "$pack" >/dev/null 2>&1; then
  echo "FAIL: sign accepted mismatched --expected-pubkey" >&2
  exit 1
fi

# Wrong verifier key fails closed.
if "$signer" verify --pubkey "$other_pub" "$pack" "$pack.sig" >/dev/null 2>&1; then
  echo "FAIL: verify accepted wrong public key" >&2
  exit 1
fi

# Tampered pack fails closed.
printf 'tamper' >> "$pack"
if "$signer" verify --pubkey "$pub_b64" "$pack" "$pack.sig" >/dev/null 2>&1; then
  echo "FAIL: verify accepted tampered pack" >&2
  exit 1
fi

echo "pack signing self-test: ok"
