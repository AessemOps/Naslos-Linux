# Buddy key fixtures (test-only)

Throwaway Ed25519 keys used by `tests/buddy_interop.rs` to prove that the
`ssh-key` 0.7 release candidate (pinned for RUSTSEC-2026-0620; see
`docs/buddy-backup.md` §2.2) still reads and writes the identities the 0.6 line
produced. **They protect nothing and must never be used for a real instance.**
Both are listed as exact-path allowlists in `.gitleaks.toml` and
`.gitleaks-history.toml`.

| File | Produced by |
| --- | --- |
| `keygen_ed25519`, `keygen_ed25519.pub` | `ssh-keygen -t ed25519 -N '' -C 'naslos test-only fixture, NOT a secret'` |
| `identity_ssh_key_0.6.json` | the `ssh-key` 0.6.7 production code path (the pre-upgrade `buddy::keys::new_identity` shape, fixed seed `[0x5a; 32]`, KEK zeroed) |

The tests assert that both parse, that the derived public line is unchanged, that
the fingerprints agree with `ssh-keygen -lf`, and that SSHSIG signatures round-trip
through `ssh-keygen -Y sign` / `-Y verify` in both directions.
