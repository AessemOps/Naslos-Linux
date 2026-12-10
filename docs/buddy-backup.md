# Buddy Backup

Buddy Backup lets one Naslos instance push backups to another Naslos instance —
or to a standalone container with two plain volumes — over a key-authenticated
HTTP API. The receiving side **cannot read what it stores**: the sender encrypts
the stream with a key only it holds, and the receiver keeps bytes it has no way to
open.

That is the whole point. A friend's NAS, a colleague's box or a cheap VPS can hold
your backups without being trusted with your data, and without either side needing
a shared secret, a VPN or an SSH account on the other machine.

Cloud backup (S3-compatible, [cloud-backup.md](cloud-backup.md)) reuses the
same envelope: the same chunk sealing, per-chain DEK wrapped to the KEK, and a
signed manifest (with a different `NCLOUD1|` signature domain). The identity and
KEK backups in §2 protect both paths; a bucket is as unreadable as a Buddy
receiver without them.

## 1. Roles and trust

| | Sender ("A") | Receiver ("B") |
| --- | --- | --- |
| Holds | Ed25519 private key, key encryption key (KEK) | only the sender's **public** key |
| Can do | push, list, restore, prune its own backups, verify signatures | account space, list what a key stored, prune, delete |
| Cannot do | — | read, modify undetectably, or forge any chunk, manifest or request |

Roles are symmetric in the product, not in the protocol: **every instance is both**
a receiver (it can accept pushes from peers) and a sender (it can push to peers).
A receiver is trusted with *availability*, never with *confidentiality* or
*integrity*:

- **Confidentiality** — AES-256-GCM, keyed by a per-chain data key that only the
  sender can unwrap.
- **Integrity** — every chunk is authenticated (GCM tag) and every manifest is
  signed by the sender's Ed25519 key.
- **Provenance** — a manifest carries the sender's key fingerprint and a signature
  over its own contents, so a receiver that rewrites metadata is caught on the next
  restore, even years later.

Two receiver flavours speak the identical protocol:

1. **A Naslos instance** — the receive API is mounted at `/api/buddy/v1/` and the
   chunks land in a ZFS dataset you choose in the UI (API-owned node settings,
   `PUT /api/system/settings`; not a Helm value).
2. **The standalone container** — `naslos-buddy-receiver`, two volumes (`/data` for
   chunks, `/config` for authorized keys), no ZFS, no Kubernetes, no database.
   Built from `rust/api/Dockerfile.receiver` (Rust).

A sender cannot tell them apart, which is deliberate: the protocol is the
interface.

**Self-send** (an instance backing itself up to its own receiver, a common way
to try the feature) has one transport note: a receiver URL that resolves back
to the sender's own node is dialed through the API's loopback listener instead
of the node's public HTTPS port. The node's port is a hostPort, and the CNI
(Cilium) does not answer hostPorts for pods on the same node, so the literal
hairpin would time out. The loopback serves the same `/api/buddy/v1/` routes
with the same Ed25519 peer authentication (request signatures cover the path,
never the host), so nothing about the protocol changes — only the socket. The
instance's own identity still has to be enrolled as a peer of its own receiver
for a self-send to be accepted. Receiver URLs on any other port are never
rewritten: a non-443/80 port means a different listener (typically the
standalone receiver flavour).

Related rate note: every peer request consumes a slot in the receiver's
replay cache for 10 minutes (per-key budget, never evicted early — that is
what makes captured requests unrepeatable). A sender that outruns the budget
gets a 401 "retry after the replay window" and re-issues the request with a
fresh nonce after a short backoff; sustained send speed converges to
budget ÷ 600s per key.

## 2. Key material

Everything lives in one file per instance — `~/.naslos/buddy-identity.json` by
default, `--identity` (or `BUDDY_IDENTITY`) to point elsewhere — created on first
use by `buddyctl identity`:

```json
{
  "version": 1,
  "name": "naslos-a",
  "publicKey": "ssh-ed25519 AAAAC3Nza… naslos-buddy naslos-a",
  "privateKey": "-----BEGIN OPENSSH PRIVATE KEY-----\n…",
  "kek": "0J8kQ…==",
  "createdAt": "2026-09-14T09:12:44Z"
}
```

- The file is written `0600`, atomically (temp file + rename).
- `publicKey` is an **OpenSSH** Ed25519 key, so `ssh-keygen -t ed25519` also
  produces usable material and what a receiver stores is an authorized-keys line.
- `kek` is the 32-byte key encryption key in base64. **Losing it means losing the
  ability to read the backups**: the receiver holds wrapped data keys it cannot
  unwrap. Back the identity file up like the data itself — ideally somewhere the
  receiver is not, because a receiver holding both the ciphertext and the KEK is
  just a receiver holding the plaintext.
- **The identity file is not encrypted at rest.** It holds the signing key and,
  unless you move it, the KEK. Anyone who can read it (a snapshot of the state
  volume, an arbitrary-file-read in the API, the admin terminal) can both
  impersonate the sender to every buddy *and* decrypt every backup. File
  permissions are `0600`, which is not the same as at-rest encryption.
- **The KEK is in a Secret by default.** The chart generates
  `naslos-buddy-kek` (or uses `buddy.kekSecret` if you set one) and always
  mounts it as `BUDDY_KEK` (optional, so a node without the Secret still starts
  and falls back to the identity file's `kek`). The env is deliberately **not**
  gated on `buddy.enabled`: the installer profile ships `buddy.enabled=false`,
  and gating it broke sending and the DR config backup on those nodes. The generated Secret carries
  `helm.sh/resource-policy: keep`, so `helm uninstall` does not delete the key
  that unwraps the received chunks; back it up out of band and remove it
  explicitly when you really mean to destroy the backup store. When
  `BUDDY_KEK` matches the `kek` field in an existing `buddy-identity.json`, the
  API strips that field on load, so a read of the state volume no longer yields
  the key that unwraps every backup. The resume state still holds each
  in-flight chain's DEK in plaintext until that push finishes.

### 2.1 KEK backup and migration (mandatory before upgrading)

The KEK is the only copy of the key that unwraps every chain's DEK. There are two
places it can live: the `kek` field of `buddy-identity.json`, and the KEK Secret
(`naslos-buddy-kek`, or `buddy.kekSecret`). They must agree. Never delete or
overwrite either copy "to clean up", and never generate a new Secret while an old
identity file still has a KEK.

**Back up both before any upgrade that touches Buddy:**

```bash
# The identity file (contains privateKey and, on older installs, the KEK).
kubectl -n naslos exec deploy/naslos-api -- cat /var/lib/naslos/buddy-identity.json   > buddy-identity.json.backup
chmod 600 buddy-identity.json.backup

# The KEK Secret that unwraps received chunks.
kubectl -n naslos get secret naslos-buddy-kek -o yaml > naslos-buddy-kek.backup.yaml
chmod 600 naslos-buddy-kek.backup.yaml
```

Keep the two backups in different places from the receiver's chunk dataset: a
receiver that holds the ciphertext, the KEK and the identity is a receiver that
holds the plaintext.

**Migration.** Older charts generated the Secret on first render but left the old
KEK in `buddy-identity.json`. Import the file KEK into the Secret once, instead of
letting the chart generate a different key:

1. Read the base64 `kek` value from the identity file (it is a 32-byte base64
   string, not a passphrase).
2. Set it in the release values and upgrade:

   ```yaml
   buddy:
     enabled: true
     kekImport: "<base64 kek from buddy-identity.json>"
   ```

   `buddy.kekImport` takes precedence when the chart renders
   `naslos-buddy-kek`; it is not a permanent setting. If an existing Secret holds
   a *different* KEK, take the backup above first: the import overwrites that
   Secret, and the old value may be the only way to read older chunks.
3. Verify one restore/verify call, then remove `buddy.kekImport` from the values
   and upgrade again. The Secret (kept by `helm.sh/resource-policy: keep`) is now
   the single source.

If the API logs `BUDDY_KEK does not match the KEK stored in the identity file`,
nothing was deleted: restore the correct Secret, or unset `BUDDY_KEK` to keep
using the file KEK, then re-run the import. Do not delete the identity file; its
private key and its KEK may be the only copies left.
- The receiver never sees this file. It stores an authorized-keys line per sender
  and nothing else secret.

### 2.2 OpenSSH parser pin (`ssh-key` 0.7 release candidate)

Identity files are read and written by the `ssh-key` crate. It is pinned to the
**`0.7.0-rc.12` release candidate** (`rust/api/Cargo.toml`) because the 0.6 line
depends on `ed25519-dalek` 2, which pins `curve25519-dalek` 4.x and is affected by
RUSTSEC-2026-0620 (fixed only in `curve25519-dalek >= 5.1.0`). There is no patched
4.x release, so moving to 0.7 — which uses `ed25519-dalek` 3 on
`curve25519-dalek` 5.1.0 — is the only alternative to suppressing the advisory.

**Risk:** the crate is an RC, and it is the parser for every persisted Buddy
identity. It is pinned exactly (`=0.7.0-rc.12`) so an upgrade is a deliberate
change, not a silent one. **Exit criterion:** move to the `0.7` stable release as
soon as it is published; the pin becomes `0.7` and this section is removed.

The format itself is unchanged — still OpenSSH Ed25519 — and both directions are
covered by `rust/api/tests/buddy_interop.rs` against fixtures produced outside
this crate (`ssh-keygen -t ed25519` and the previous production code path on
`ssh-key` 0.6.7): both parse, fingerprints match `ssh-keygen -lf`, keys derive
their stored public line, and SSHSIG signatures round-trip with
`ssh-keygen -Y sign` / `-Y verify`.

## 3. What goes over the wire

### 3.1 Signing (ssh-style, not a shared secret)

Every request carries four headers:

| Header | Content |
| --- | --- |
| `X-Buddy-Key` | key id, ssh-style fingerprint (`SHA256:…`) |
| `X-Buddy-Timestamp` | Unix seconds |
| `X-Buddy-Nonce` | 128-bit random, base64 |
| `X-Buddy-Signature` | base64 Ed25519 signature |

The signature covers this exact string, newline-separated:

```
BUDDY2
<receiver identity>
PUT
/api/buddy/v1/chunks/naslos-a/data?chain=1f3c&index=7
<sha256 hex of the request body>
1757843251
5c2nQw==
```

The second line is the **audience**: a per-instance random id derived from the
receiver's process instance and published, with the display name, by the
read-only `/status` call. A sender learns it from `/status` and signs every later
request with it, so a request captured for buddy A does not verify at buddy B
even if both authorize the same sender key and share a display name — the
cross-receiver replay that `BUDDY1` allowed. The audience is unique per receiver
instance; the `BUDDY_NAME` value (`naslos-a`, `naslos-b`, …) is display text and
no longer part of the security binding. `/status` is the one call a sender may
sign with an empty audience (it cannot know the id yet); the receiver accepts
that only there. A receiver restarted with a new instance id invalidates captured
requests; a sender discovers the new id on its next `/status` call.

Because the audience, method, full URI (query string and mount prefix included),
body digest, timestamp and nonce are all inside it, a captured request cannot be
replayed twice inside the clock-skew window — nor at a different receiver: the
receiver records each nonce it has
seen, per key, bounded in memory and persisted next to its store (`.nonces`) so a
restart cannot re-arm the window. If that file cannot be written the request is
refused (fail closed), so a read-only store cannot silently lose replay
protection. A captured request cannot be
pointed at another path, another body, or replayed later. The receiver additionally:

- rejects a timestamp more than **5 minutes** from its own clock;
- remembers nonces for twice that window and refuses a repeat;
- burns a nonce only *after* the signature verified, so junk traffic cannot exhaust
  a peer's nonces.

A signature mismatch reports what was signed, because the usual cause is a proxy
that rewrites the path — an error nobody can debug otherwise.

### 3.2 Endpoints (all under `/api/buddy/v1`)

| Method | Path | Purpose |
| --- | --- | --- |
| POST | `/enroll` | Bootstrap: a peer presents the receiver's one-time token and its public key. The only unsigned call. The token is burned before the key is authorized (a failed write fails the enrollment), and the requested quota is capped at the receiver's configured default. **The token is a bearer secret: send this call over HTTPS or a trusted private network only.** |
| GET | `/status` | Free space, bytes stored for this key, quota, sources, last backup, current chain per source |
| GET | `/backups` | Rows: source, chain, kind, created, chunks, stored bytes |
| GET | `/chains/{source}` | Chain list (newest first) with GUIDs, for showing a source's history. Bounded to the newest 500 chains and reports `truncated`/`total` |
| GET | `/sequence/{source}?chain=` | The chains a restore must apply, oldest first, followed through the receiver's GUID index. This is what a restore uses, so its work is proportional to the sequence rather than to the source's whole history |
| GET | `/chunks/{source}?chain=` | Chunk list: index + digest of each stored sealed chunk |
| GET | `/chunks/{source}?chain=&index=` | One sealed chunk (raw bytes) |
| PUT | `/chunks/{source}?chain=&index=` | Upload one sealed chunk (idempotent) |
| GET | `/manifest/{source}?chain=` | A manifest (`chain` omitted = current chain) |
| PUT | `/manifest/{source}` | Publish a signed manifest; refused unless every chunk it lists is present |
| POST | `/prune/{source}` | `{"keep": N}` — keep the newest N **lineages**, delete the rest. A lineage is a full chain plus its GUID-contiguous incrementals; the lineage holding the newest chain is always kept, and a lineage is deletable only when a newer lineage has a published full. Whole lineages are deleted newest-link first, manifest before chunks, so an incremental never loses its base and a keep-count may retain more chains than asked |

The index travels as a **query parameter** rather than a path segment because a
source can itself contain slashes (`naslos-a/tank/data`); guessing where the source
ends would be a correctness bug waiting to happen.

Owner-facing endpoints on a Naslos instance (not peer-facing):

| Method | Path | Purpose |
| --- | --- | --- |
| GET | `/api/buddy/status` | Receiver state for the UI: free space, peers, stored backups |
| GET/POST/DELETE | `/api/buddy/peers` | List / authorize / revoke peer keys |

`/api/buddy/peers` hands out storage access, so it goes through the owner gate like
every other owner route (SEC-10): the request must carry the proxy-issued shared
secret **and** the identity header, so a client that can reach the API directly
cannot authorize a key by sending a header itself. The peer API is deliberately
*not* gated that way: a peer cannot complete an interactive login, which is the
whole reason it authenticates with its own key.

### 3.3 Pushing and resuming

A push is a loop of independent requests — seal 1 MiB, PUT it, repeat — followed by
the signed manifest. Nothing is one long-lived connection, which is what makes an
interrupted push cheap to resume:

1. The sender writes a **chain state** file (chain id, data key, nonce prefix,
   `0600`) *before* the first chunk leaves, so a crash cannot lose the ability to
   finish.
2. `GET /chunks/{source}?chain=…` returns what already arrived, with a digest per
   chunk.
3. Chunks already present are **verified by digest** and skipped; only the missing
   ones are re-sent.
4. If the source changed since the interruption the digests differ and the resume
   **fails loudly** instead of stitching two versions of the data into one chain.
   Start a new chain (drop `--resume`).
5. After the manifest is published the chain is complete and the state file is
   removed.

### 3.4 Stream deadlines

The API's normal agent calls have a **total** 180 s deadline. The streaming
paths (`GET /api/v1/zfs/send/...`, `POST /api/v1/zfs/receive/...`) do not: a
backup that keeps making progress may legitimately run for hours, and SEC-2026-D9
removed their total deadline on the agent side.

Instead, the streaming client enforces two bounds:

| Bound | Default | Env / value |
| --- | --- | --- |
| Connect | 10 s | fixed |
| Idle between body chunks | 300 s | `AGENT_STREAM_IDLE_TIMEOUT_SECS` (chart: `api.agentStreamIdleTimeoutSecs`) |

A peer that stops sending for longer than the idle deadline is cut and the
operation fails; it can be resumed (the chain state makes that cheap). A send or
restore that silently stops after three minutes is therefore a configuration or
network symptom, not the client giving up — check the value above and the node's
`zfs` progress. Regression coverage lives in `rust/api/src/agent.rs`
(`agent::tests::send_stream_*`).


### Consistency guarantees

- **Replay cache:** a nonce is kept for its full window. When a key reaches the
  per-key cap the receiver refuses new requests instead of evicting an
  unexpired nonce (eviction made a captured request replayable). The append is
  fsynced and is serialized with compaction under one lock; compaction runs on
  a growth factor (the file must at least double), never on every request. A
  malformed `.nonces` line makes the receiver refuse peer requests until the
  file is repaired, rather than silently forgetting replay entries.
- **Manifest rollback:** `sequence` is monotonic across a source's whole chain
  history, not just within one chain. A manifest on a new chain whose sequence
  is lower than the current chain's is refused, and an equal-sequence re-PUT is
  accepted only when it is byte-identical to the stored manifest.
- **Manifest accounting:** a published manifest must list chunks that exist and
  are exactly the `sealedBytes` it claims. Manifest, GUID index and
  `current.json` bytes are quota-charged like chunks.
- **Quota accounting:** every stored file is billed as at least one filesystem
  block and rounded up to whole blocks, so zero- or one-byte writes cannot skip
  the quota or the free-space reserve. Usage is computed under the same lock as
  the quota check and is re-read after a prune.
- **Revocation is durable:** a peer revoke, MCP-token revoke or schedule delete
  is written to disk before the in-memory store changes. A failed write (full
  or read-only state volume) returns an error and leaves the principal
  authorized; it never looks revoked until the next restart.
- **One job per `(receiver, source)`:** the conflict check and job registration
  happen under one lock, so two sends cannot share and overwrite one resume
  state file.
- **Scheduled outcomes are recorded:** each terminal job result updates
  `lastRun`, `lastResult`, `lastError` and the per-receiver result map, so the
  Schedules page reflects a failing nightly backup instead of showing nothing.
- **Restore target:** the dataset name is validated at the API before any
  stream is opened, and concurrent restores of one dataset are refused.
- **Only 2xx is success:** the sender treats every redirect or error status as
  a failed push, so a redirecting intermediate cannot produce a false
  "backed up" result, and the resume state survives the failure.
- **Signed manifest ↔ summary:** the restore cross-checks `fromGUID`, `toGUID`,
  `kind`, `fromSnapshot` and `toSnapshot` between the unsigned chain listing
  and the signed manifest before writing plaintext.

## 4. The envelope

The plaintext stream is cut into fixed 1 MiB chunks; each chunk is sealed on its
own. One sealed chunk on disk:

```
"NBC2" magic(4) | plainLen(4, big-endian) | nonce(12) | AES-256-GCM ciphertext + tag
```

- **Key** — a fresh 256-bit data key (DEK) per chain segment.
- **Nonce** — `streamPrefix(6 random bytes) || generation(2, big-endian) ||
  chunkIndex(4, big-endian)`, unique per (key, generation, index) by construction,
  which is the property GCM depends on. The **generation** is bumped whenever a
  resumed push has to re-seal the interrupted tail, so the replacement never
  reuses the partial chunk's `(key, nonce)` pair — the fix for the nonce-reuse
  found in the 2026-09-21 audit (PF-H2). Each chunk's generation is recorded in
  the signed manifest and bound into its AAD.
- **AAD** — `NB2|<source>|<chain>|<generation>|<index>|<plainLen>`, so chunks
  cannot be reordered, swapped between chains, moved between sources, or
  truncated undetected.
- **DEK wrapping** — the DEK is sealed with the owner's KEK and travels in the
  manifest (`AAD: NB2|dek|<source>|<chain>`), so a restore needs the owner's KEK
  and nothing from the receiver.

The manifest carries the chain's metadata, a monotonic **sequence** per
`(receiver, source)`, the chunk list (`index`, plain bytes, sealed bytes, nonce
generation, SHA-256 of the **plaintext**), the wrapped DEK, the sender's key id,
and an Ed25519 signature over all of it. The receiver can verify the signature and
the presence of every chunk; only the owner can check the plaintext digests — which
is exactly the intended asymmetry. `createdAt` is canonicalized to millisecond
precision before signing and verification, so a Rust sender and a Go sender sign
identical bytes for the same timestamp.

Owners verify the manifest is the one they asked for: the restore sequence must
start at a full send (`fromGUID` empty), be contiguous (`fromGUID` of each chain
equals the previous `toGUID`), have strictly increasing sequences, and not end
older than the last sequence this sender published. Each requested manifest must
match the sequence value validated for its chain. A hostile buddy therefore
cannot answer with another source's, a stale, or an incomplete but validly
signed backup (PF-H3 / SEC-2026-C3).

> **Protocol version.** The envelope is **v2** (`NBC2`/`NB2`). A v2 sender and a v2
> receiver are required on both ends: an in-flight chain created by an earlier v1
> sender will not verify against a v2 receiver, and vice versa. Finish or discard
> pre-upgrade chains before upgrading a peer, and start a new chain after.

## 5. Operating it

### 5.1 Receiver: a Naslos instance

```bash
# 1. A dataset of its own for received chunks (the API is not a host writer, so
#    this is a deliberate operator step). On the VM layout that is:
zpool list                                   # e.g. pool "test"
zfs create test/naslos-buddy                 # -> /var/mnt/test/naslos-buddy

# 1b. The dataset ownership is fixed automatically: when you enable receive in
#     the UI (or PUT /api/system/settings), the API asks the agent to validate
#     the dataset and chown its root to 65532:65532 (the API user). The API then
#     proves it can write into the dataset before saving the setting, so a
#     permission problem surfaces at save time instead of the first push.
#     If the agent cannot chown (a read-only mount, for instance), the save is
#     refused with that message; the manual fallback is:
# chown 65532:65532 /var/mnt/test/naslos-buddy


## Receiver dataset: API-owned setting and the fixed pools mount

**Decision (D1):** the receive toggle and dataset are API-owned state, not Helm
values. The chart always renders the receiver plumbing; the API reads
`node-settings.json`, seeds it once from the legacy `buddy.enabled` /
`buddy.receiveHostPath` values, and then ignores Helm. This is what makes a
UI-enabled receiver survive a web upgrade: the installer override rebuild only
keeps the eight installer keys, so anything stored in Helm is reset on upgrade.

A **web upgrade seeds before the new release is applied**: the upgrader reads the
current release with `helm get values` and writes `node-settings.json` only when
it does not exist yet, then runs `helm upgrade --reset-values` from the new pack.
It must not seed from the post-upgrade render: `overrides::rebuild` drops every
`buddy.*` key and `values-installer.yaml` ships `buddy.enabled: false`, so a
Helm-enabled receive would be lost exactly on the path D1 exists for. A fresh
`make install-vm` instead seeds from the chart-rendered `NASLOS_BUDDY_SEED_*`
values on the API's first start.

The seed stores the legacy host **mountpoint**, not an inferred dataset name. A
dataset can have a custom `zfs set mountpoint`, so the startup reconciler asks
the agent for the dataset whose mountpoint matches (`dataset_for_mountpoint`)
and validates that name. A seed whose mountpoint cannot be resolved stays
disabled and the panel explains why.

**Startup is fail-closed.** The API starts with no live receiver: every public
peer route answers `503` until the startup reconciler has validated the saved
dataset through the agent (or an admin `PUT` has). The saved file is only a
hint that a dataset *was* valid; the dataset may be unmounted, mid-mount-
propagation, or gone, and `Store::put_chunk_within` creates directories on push.
Serving peers from the file before validation would let a push land on the
parent dataset's placeholder directory. The reconciler re-reads the settings
before every retry and stops if an admin changed or disabled them, so it can
never re-enable a receiver an operator just turned off. The same applies when it
gives up: it clears the live receiver only if the setting's generation is still
the one it started from (checked under the apply lock), so it cannot wipe a
receiver an admin published while the last agent call was in flight.

**Choosing a dataset also checks isolation.** Before the agent chowns the root
(which would otherwise break an app's `10001:10000` access), the API refuses a
dataset that overlaps a registered app dataset (naming the record and its
owner/attachments) or a share path, with `409`. The check and a claim on the
candidate mountpoint happen under the dataset registry's lock, before the agent
chowns it; the registry's own add path refuses a dataset that overlaps that
claim. A concurrent `POST /api/datasets/registry` therefore cannot land on a
receive dataset while the agent round-trip is in flight, and a failed apply
releases the claim. Once committed, the live receive mount stays in the
registration overlap guard.

**HostPath mechanism (chosen: fixed parent mount + code-enforced subpath).** A
dataset selected at runtime cannot be added as a new `hostPath` volume without a
pod-spec change, and mutating the Deployment from the API is a live patch
(gotcha #15). Instead the chart mounts the ZFS pools root once, read-write, at
`buddy.poolsHostPath` → `buddy.poolsMountPath` (`/var/mnt` → `/pools`) with
`mountPropagation: HostToContainer`, so datasets mounted after the pod starts
are visible. The read-only `/var/mnt` share-validation mount is kept separate.

The API never accepts a client-supplied host path:

1. `PUT /api/system/settings` sends only a dataset name to the agent.
2. The agent requires the dataset to exist, be mounted in the node's mount
   namespace, be unencrypted, and be a child of `/var/mnt`; it chowns the
   dataset root to the API user (65532) and returns the host mountpoint.
3. The API maps that mountpoint under `/pools` (`tank/naslos-buddy` →
   `/pools/tank/naslos-buddy`) and rejects `..`, absolute components or any
   path outside the root (`rust/api/src/node_settings.rs`).

Why not stream through the agent? The receiver store is a mature filesystem
implementation (resume, prune, per-key quotas, atomic manifest publish); routing
every 1 MiB chunk through the agent would add a new streaming RPC and a second
data path to secure, for no isolation the ownership+subpath checks do not
already provide. Why not patch the pod? It would be a live fix that a fresh
install cannot reproduce.

**Owner decision: the pools mount is wider than the code path.** The API pod
runs with `supplementalGroups: [10000]` because share paths and dataset
registries are owned `10001:10000` mode `2770`, and the API `stat`s them on the
read-only `/var/mnt` mount (share validation, registry checks). That group is
pod-level (`supplementalGroups` cannot be set per container, so a sidecar does
not narrow it), and it applies to the read-write `/pools` mount too. The code
only ever writes under the validated dataset, but the *mount* gives the API
process write access to every share dataset (create/rename/delete). The
in-template and design claims were corrected accordingly; this is an accepted
residual, not an enforcement boundary. Closing it needs either dropping group
10000 (the API then cannot traverse the mode-2770 share datasets) or moving the
receive writer to a process/container that does not carry the share group — both
are follow-up work, not part of D1. A compromised API is already a full
platform compromise (it holds the proxy secret, kube credentials and the state
volume); this mount widens the blast radius from share *reads* to share *writes*.


# 1c. Make sure the dataset is mounted *in the host's mount namespace*, or the
#     API's hostPath will bind the parent dataset's directory instead and your
#     backups will quietly land on the pool root (no quota isolation). On Talos
#     the agent and terminal containers mount /host with
#     mountPropagation: HostToContainer, which is one-way: a `zfs create` run
#     inside a pod mounts the dataset only inside *that pod's* namespace. The
#     host mounts it at boot (the ZFS extension runs `zfs mount -a`), so either
#     reboot the node after creating the dataset, or create it from a
#     host-context process - then verify from a *fresh* pod:
#       kubectl run check --rm -it --image=busybox:1.36 --restart=Never \
#         --overrides='{"spec":{"containers":[{"name":"c","image":"busybox:1.36",
#         "command":["df","-h","/data"],"volumeMounts":[{"name":"d","mountPath":"/data"}]}],
#         "volumes":[{"name":"d","hostPath":{"path":"/var/mnt/test/naslos-buddy","type":"Directory"}}]}}'
#     `Filesystem ... test/naslos-buddy` = correct. Bare `test` = the dataset is
#     not mounted on the host yet: fix that before enabling Buddy Backup, then
#     restart the API deployment so its bind mount picks the dataset up.

# 2. Enable the receive side in the UI (System -> Backups -> Receive settings) or
#    with the settings API. The chart always renders the receiver plumbing; the
#    API owns "enabled" and the dataset, so a web upgrade cannot reset it (D1).
#    The API validates the dataset through the agent (exists, mounted,
#    unencrypted) and answers 503 until it is configured.
curl -sk https://naslos.local/api/system/settings \
  -H 'Content-Type: application/json' \
  --data '{"buddy":{"receiveEnabled":true,"receiveDataset":"test/naslos-buddy"}}'

Receiver mutations — enroll, chunk upload, manifest publish and prune — are
written to the audit log with the peer's key fingerprint as the actor. While the
audit log is degraded the receiver answers `503` and refuses the mutation instead
of storing data it cannot account for.

# 3. Optional: let the first peer authorize itself with a one-time token.
kubectl -n naslos create secret generic naslos-buddy \
  --from-literal=enrollToken="$(openssl rand -hex 16)"
helm upgrade … --set buddy.enrollTokenSecret=naslos-buddy
```

Peers reach this API the same way the UI does — through the ingress, on the
`/api/buddy/v1/` path (Authelia bypasses that prefix; peers authenticate with
their own Ed25519 keys). **No new port and no separate listener**; nothing else
about the deployment changes.

The nginx in front of the UI raises `client_max_body_size` to 8 MB for
`/api/buddy/` specifically, because its default of 1 MB would reject every 1 MiB
chunk with a 413 before it reached the API. That is the kind of thing that only
shows up on the first real push, so the location exists from the start.

### 5.2 Sender: `buddyctl`

```bash
# create (or show) this instance's identity — its public key is what a receiver authorizes
buddyctl identity --name naslos-a

# authorize that key on a receiver that has a token (the token is single use)
buddyctl enroll https://naslos-b --token <token> --sources naslos-a/

# a directory (archived as tar) — no ZFS needed on either side
buddyctl push https://naslos-b --source naslos-a/data --dir /var/mnt/test/data

# a ZFS stream, incrementally, resumable
zfs snapshot test/data@buddy-$(date +%F)
zfs send -w -i @yesterday test/data@buddy-$(date +%F) \
  | buddyctl push https://naslos-b --source naslos-a/data --kind zfs-send

# what the receiver knows: space left, what is stored, when the last backup was
buddyctl status https://naslos-b
buddyctl backups https://naslos-b

# verify without writing anything, then restore
buddyctl restore https://naslos-b --source naslos-a/data --verify-only
buddyctl restore https://naslos-b --source naslos-a/data --dir ./restored

# or straight back into ZFS
buddyctl restore https://naslos-b --source naslos-a/data | zfs recv test/data-restored

# retention, asked of the receiver
buddyctl prune https://naslos-b --source naslos-a/data --keep 7
```

`buddyctl` is built from the repo (`make buddyctl` → `bin/buddyctl`) and needs only
network access to the receiver: it is not a cluster component.

Every chain is verified end-to-end **before** the first `zfs receive`. Each
manifest's `fromGUID`, `toGUID`, `kind`, `fromSnapshot` and `toSnapshot` are
cross-checked against the receiver's chain summary before a single plaintext
byte is written: the summary is receiver-supplied and unsigned, so a receiver
cannot pair a validly signed manifest with a different listing entry. When the
destination dataset already exists the API snapshots it first, records the
applied-chain index beside the identity, and on any failure rolls the dataset
back to that snapshot and deletes it; a failed restore therefore leaves the
destination as it was and is never reported as successful. The snapshot is
destroyed **only after** a successful rollback: if the rollback fails, both the
snapshot and the progress marker are kept and the error names the snapshot, so
the data can still be recovered. A destination that did not exist before the
restore is destroyed on failure instead of being left half-applied. A
successful restore removes the progress marker before destroying the
pre-restore snapshot. Before acting on a marker, a restore probes the agent's
live snapshot listing: a snapshot absent from a successful listing is treated
as already gone, so a crash or failed unlink in that window cannot block later
restores. A listing failure keeps the marker unless the destination dataset
itself is gone (nothing left to recover), in which case the stale marker is
dropped and a fresh restore recreates the dataset. If a failed receive has lost
its rollback point while the destination dataset still exists, the destination
may be half-applied with no rollback point: the marker records a `rollbackLost`
flag, the error says so, and every later restore refuses with 409 naming the
dataset until an operator destroys the dataset (which removes the wedge) or
verifies/repairs it manually and removes the marker. Otherwise a marker is
dropped only after the rollback succeeded. Restores of the same destination
dataset are serialized: a second request while one is running is refused, and
the progress marker is keyed by source **and** dataset and is removed only once
the dataset it names has been recovered.

The freshness check has one honest limitation: the signed manifest proves the
sender produced that chain, but replaying an older signed chain is only
detectable against the sender's local per-source publish anchor
(`buddy-sequences/` beside the identity file). On a machine that never
published to that receiver (`last_published_sequence == 0`) there is no anchor,
so a receiver that consistently withholds newer chains cannot be detected by
freshness alone. Integrity (signature, chunk digests, GUID/kind/snapshot
cross-checks, contiguity) still holds. Keep `buddy-sequences/` with the
identity backup when moving an instance.

An interrupted push is continued, not restarted:

```bash
buddyctl push $RECEIVER --source naslos-a/data --dir /var/mnt/test/data   # dies at 80%
buddyctl push $RECEIVER --source naslos-a/data --dir /var/mnt/test/data --resume
```

### 5.3 Backing up an instance from itself

An instance can also back *itself* up: the API drives the node's `zfs send`, streams
it into the encrypted push, and can restore it back into ZFS. No `buddyctl`, no
shell, no operator piping:

The owner-facing buddy routes sit behind the same gate as the UI, so a direct
call needs the proxy secret and identity headers, from a source the API's
NetworkPolicy allows (the terminal pod in `naslos-privileged`, or the
Traefik/UI pods) — the old UI NodePort on `:30080` no longer exists. The
examples below run from the terminal pod; in the UI, Traefik injects the same
headers automatically once you are logged in.

```bash
BASE=http://naslos-api.naslos.svc.cluster.local:8080
SECRET=$(kubectl -n naslos get secret naslos-proxy -o jsonpath='{.data.secret}' | base64 -d)
AUTH=(-H "X-Naslos-Proxy-Secret: $SECRET" -H 'Remote-User: admin' -H 'Remote-Groups: naslos_admins')

# 1. Create this instance's key (its public key is what the buddy authorizes).
curl -sX POST "${AUTH[@]}" -H 'Content-Type: application/json' \
  -d '{"name":"naslos-a"}' $BASE/api/buddy/identity

# 2. Back a dataset up. The API answers 202 with a job id immediately and runs
#    the send under a server-owned context (a disconnected client no longer
#    kills it); poll the job for progress and cancel it with DELETE.
curl -sX POST "${AUTH[@]}" -H 'Content-Type: application/json' \
  -d '{"dataset":"test/data","source":"naslos-a/test","receiver":"https://naslos-b"}' \
  $BASE/api/buddy/send                       # → {"jobId":"…","status":"started"}
curl -s "${AUTH[@]}" $BASE/api/buddy/jobs/<jobId>
curl -sX DELETE "${AUTH[@]}" $BASE/api/buddy/jobs/<jobId>   # cancel

# 3. Prove the backup is intact without touching ZFS: it decrypts the stored
#    stream and hashes every chain.
curl -sX POST "${AUTH[@]}" -H 'Content-Type: application/json' \
  -d '{"source":"naslos-a/test","receiver":"https://naslos-b","verify":true}' \
  $BASE/api/buddy/restore

# 4. Restore it (or an older chain) into a dataset.
curl -sX POST "${AUTH[@]}" -H 'Content-Type: application/json' \
  -d '{"source":"naslos-a/test","receiver":"https://naslos-b","dataset":"test/restored"}' \
  $BASE/api/buddy/restore
```

What the send does, in order:

1. Resolves the base: the buddy's manifest records the **GUID** of the snapshot it
   was given, and the node is asked which local snapshot carries that GUID. GUIDs,
   not names, are what make the incremental decision safe - a renamed snapshot still
   counts, and a destroyed one is *known* to be gone.
2. Snapshots the dataset (`buddy-<UTC>-<4 hex>`; the random suffix exists because two
   sends in the same second would otherwise collide). After a successful publish it
   keeps the newest Buddy snapshot (the base for the next incremental) plus the
   job's `pruneKeep` older ones, and destroys the rest, so repeated sends do not
   leak snapshots. A snapshot that is another receiver's base is **never**
   destroyed: the protected set is every receiver this dataset is sent to (the
   current one plus each receiver in a schedule for it), each contributing its
   newest published `toGUID` from the locally persisted per-receiver anchor. A
   fan-out schedule to A and B therefore cannot destroy B's incremental base while
   sending to A.
3. Asks the node for a dry-run size (`zfs send -nP`), streams the send, encrypts and
   uploads it, and only then publishes the signed manifest.
4. If the stream came in short of that estimate by more than the allowance, **no
   manifest is published** and the API says to retry: the chunks stay, the resume
   state stays, and the next attempt continues the same chain with the same snapshot,
   so the buddy skips what it already has.

That last point is worth spelling out, because it is what makes a multi-terabyte
backup over a flaky link tolerable: an interrupted send is resumed, not restarted.
The resume state (chain id, data key, nonce prefix, snapshot pair) lives beside the
identity on the persistent volume, is written `0600` before the first chunk leaves,
and is deleted once the manifest is published.

A restore is usually a **sequence**: the newest backup is normally an incremental,
and ZFS refuses an incremental stream whose base is missing. The API therefore works
out the sequence (the last full send, then each incremental in order, following the
recorded GUID links), applies them into the destination, and refuses up front if a
link is missing - rather than applying half a backup and leaving you to notice.

### 5.4 Receiver: the standalone container

```bash
docker build -f rust/api/Dockerfile.receiver -t naslos-buddy-receiver .

mkdir -p /srv/buddy-data /srv/buddy-config
# The image is distroless and runs as its unprivileged "nonroot" user (uid 65532,
# the same one the API runs as), so hand it both volumes:
sudo chown -R 65532:65532 /srv/buddy-data /srv/buddy-config

docker run -d --name buddy-receiver --restart unless-stopped \
  -p 8484:8484 \
  -e BUDDY_ENROLL_TOKEN="$(openssl rand -hex 16)" \
  -e BUDDY_NAME=backup-nas \
  -v /srv/buddy-data:/data \
  -v /srv/buddy-config:/config \
  naslos-buddy-receiver
```

Senders then use that receiver exactly as they would use a Naslos instance: the
URL of the TLS terminator in front of it, or `http://host:8484` only on a
trusted private network.

> **Do not enroll over plain HTTP.** The receiver itself speaks plain HTTP on
> port 8484. The `/enroll` call carries the **one-time enrollment token** in the
> request body, and `http://` exposes it (and every later request's metadata) to
> anyone on the path. Run a TLS terminator in front of it — Caddy, nginx,
> stunnel, or the ingress you already operate — and use its `https://` URL for
> enrollment and sends, or restrict port 8484 to a trusted private network or
> VPN. Chunks and manifests are end-to-end encrypted and signed, so a
> compromised transport cannot read or forge backups; it can still steal a
> not-yet-burned enrollment token and authorize its own key.

Two volumes are all the state there is: `/data` (ciphertext) and `/config`
(`peers.json`). Keep a copy of `/config` if you want to keep the authorized keys,
or to move them to another receiver.

## 6. The restore drill

A backup nobody has restored is a hope, not a backup. The drill:

```bash
# 1. Push
zfs snapshot test/data@drill
zfs send -w test/data@drill | buddyctl push $RECEIVER --source drill/data --kind zfs-send

# 2. Destroy the source, for real
zfs destroy -r test/data

# 3. Restore it back
buddyctl restore $RECEIVER --source drill/data | zfs recv test/data

# 4. Compare
zfs diff test/data@drill test/data      # no output = identical
```

The negative half of the drill matters as much: corrupt one sealed chunk in the
receiver's store and confirm `buddyctl restore` **fails** with an authentication
error instead of writing damaged data. The Rust buddy suite in
`rust/api/src/buddy/` automates exactly that.

## 7. What is protected, and what is not

**Protected**

- The receiver cannot read a backup, and cannot hand a third party anything
  readable: it holds ciphertext and a wrapped key it cannot unwrap.
- Silent corruption is not possible: a flipped bit, a missing chunk, a swapped
  chunk, a truncated chunk or an edited manifest all fail verification.
- A captured request cannot be replayed. A stolen key file is the only thing that
  can impersonate a sender, and revoking that key (`DELETE /api/buddy/peers?name=…`)
  stops further pushes immediately.
- A sender cannot write outside its own namespace, beyond its quota, or into
  another key's tree: the source name is validated (relative, lowercase, no
  `..`, no dot-led path segment), scope is enforced per key, chain ids are
  restricted to `[a-z0-9]{1,64}`, chunks must be structurally valid `NBC2`
  envelopes within the chain's index cap, and quota plus the free-space reserve
  are checked before every write — including manifests.

**Not protected (yet)**

- **Transport privacy.** Encrypting the payload is not encrypting the metadata or
  the connection: an observer sees source names, chain ids, sizes and timing.
  Terminate TLS in front of the API (the ingress you already run) if that matters.
- **Availability.** A receiver can delete backups or refuse requests, and it cannot
  be stopped by cryptography. That is what a second buddy is for.
- **A revoked key's old chunks stay** until they are pruned: revoking stops new
  pushes, it is not a delete. The API says so in its response, deliberately.
- **Scheduling and retention are built in.** Schedules (`hourly|daily|weekly` +
  run-at time, `GET/POST/DELETE /api/buddy/schedules`, stored at
  `BUDDY_SCHEDULES`) run sends through the async job path, prune to `pruneKeep`
  on success and notify via ntfy (`backup_success` / `backup_failure`). The
  `/backups` page manages them, starts manual sends with live progress and
  verifies restores. A schedule file that cannot be parsed is preserved as
  `BUDDY_SCHEDULES.corrupt-<epoch>` and mutations are refused until it is
  repaired, so a corrupt store is never silently replaced with an empty one.
- **Retention never breaks a sequence.** `pruneKeep` counts *lineages*, not
  chains: a lineage is a full plus its GUID-contiguous incrementals, and it is
  deleted whole (newest link first, manifest before chunks) only when a newer
  lineage has a published full. Asking for `keep=1` on an endless incremental
  lineage therefore keeps it **whole**; that is deliberate, because the
  alternative is a backup that verifies as unrestorable long after the schedule
  reported success. A duplicate forced full starts a new lineage, so the old one
  becomes deletable once the new full is published.
- **Schedules force a periodic full.** Every schedule carries `fullEvery`
  (default 30, `0` disables); on the Nth run the send is forced full, which
  starts a new lineage and lets the receiver's retention reclaim the old one.
  A forced full only happens when the schedule also sets `pruneKeep` > 0, since
  without retention the old lineage would accumulate; the forced full still
  passes the normal truncation/content checks. A manual `force` only bypasses
  the two "evidence unavailable" refusals (the agent cannot estimate the send,
  or the dataset's used space cannot be read); the shortfall check always runs
  and the content check still runs whenever `used` is available. The counter
  (`sendsSinceFull`) resets after a forced full, and an older schedule file
  without the field loads with the default.
- **Interrupted pushes are reclaimed.** A chain directory with no
  `manifest.json` (a cancelled or crashed push) has no `toGUID`, so nothing can
  descend from it; a prune deletes it once it has been untouched for 24 h
  (`UNPUBLISHED_CHAIN_GRACE`), so a live upload streaming into a fresh chain is
  never deleted mid-flight. A manifest that exists but cannot be read or parsed
  is treated as published and kept: a transient read error must never destroy a
  restorable backup.
- **Anchors expire.** The per-receiver anchor that protects a sender's
  incremental base is honoured for 30 days (`ANCHOR_RETENTION`) after the last
  successful send, so a retired receiver or a changed URL cannot pin a source
  snapshot forever. An anchor written before the `updatedAt` field existed uses
  its file mtime (rewritten on every successful send) as that timestamp.
- **A send refuses a dataset the node cannot see.** `zfs send` runs in the host's
  mount namespace; a dataset created from inside a pod is mounted in that pod's
  namespace only, so sending it would capture an empty filesystem and still report
  success. The send checks the agent's `mounted` state first and refuses with the
  fix (`zfs mount <dataset>` on the node, or a reboot) rather than storing a
  worthless chain. Datasets whose mountpoint is `none`/`legacy` are unaffected.
- **Cancelling a send is prompt.** A cancelled job aborts the in-flight chunk
  request (the buddy client's calls are context-bound) and stops between chunks, so
  `DELETE /api/buddy/jobs/{id}` does not wait for a stalled receiver.
- **Enrollment is single use across restarts.** The receiver records the spent
  token in its store (`.enroll-used`) *before* authorizing the key; if that write
  fails the enrollment fails, and a peer name cannot be re-keyed without an
  explicit revoke, so a leaked token cannot substitute a key after a restart. A
  peer's self-declared quota is capped by `BUDDY_DEFAULT_QUOTA_BYTES`.
- **The receiver exists only when configured.** Buddy receive is API-owned
  (D1): the setting lives in `node-settings.json` on the state volume, not in
  Helm. There is no fallback to the state/config volume for chunks. The peer
  routes are always mounted but answer `/api/buddy/v1/*` with `503 Service
  Unavailable` until a dataset is configured (it used to panic the API process
  on the first request; AUD-2611-T6-1). Enabling/disabling takes effect without
  a restart and survives a web upgrade.
- **tar payloads lose symlinks, devices and xattrs** in v1, and only regular files
  and directories are archived. For filesystems that need all of it, send a ZFS
  stream (`--kind zfs-send`), which preserves everything by construction.
- **A chain is immutable.** A source that changes between push and resume must
  start a new chain; the sender refuses to mix versions rather than guess.

## 8. Troubleshooting

| Symptom | Cause and fix |
| --- | --- |
| `signature verification failed (signed request: …)` | The path that was signed is in the message: a proxy that rewrites the URL breaks it, and so does a clock more than 5 minutes off. Compare the printed URI with what the receiver serves. |
| `unknown key SHA256:…` | The sending key is not authorized on the receiver. `buddyctl enroll … --token …`, or authorize the public key from `buddyctl identity`. |
| `this request was already used (nonce replay)` | Two identical signed requests: a proxy retrying a request is the usual cause. Signatures are single-use by design. |
| 413 on a chunk, or `client_max_body_size` in a proxy log | A proxy in front limits the body. The UI's nginx needs the `/api/buddy/` location (it is in `ui/nginx.conf`). |
| `mkdir …/SHA256_…: permission denied` or a save that reports it cannot write into the receive store | The receive dataset is not writable by the API's user. The API runs as uid 65532 and the agent chowns the dataset root when you enable receive; if that failed (a read-only mount, for instance) the save is refused with the reason, and the fallback is `chown 65532:65532 /var/mnt/<pool>/naslos-buddy` on the node then save again (hostPath volumes ignore `fsGroup`). |
| Backups work but the dataset's `USED` stays ~0 while the pool's grows | The dataset is not mounted in the host namespace, so the API bind-mounted the parent dataset's directory. On Talos a `zfs create` from inside a pod mounts only in that pod's namespace (`mountPropagation: HostToContainer` is one-way), and writes through the mountpoint land on the **parent** dataset instead. Detect it with `df -h` from a fresh pod on the mount path: it must name `<pool>/naslos-buddy`, not the pool. Workarounds: reboot the node (the ZFS extension runs `zfs mount -a` at boot), or populate the dataset with `zfs receive` instead of writing through its mountpoint. |
| `the send stream ended early (N of at least M bytes)` | The node's `zfs send` died mid-stream, so nothing was published. Retry the same send: it continues the same chain and the buddy skips the chunks it already has. Note the dry-run estimate is close but not exact (measured: +232 B on a 44 KB full send, +9.7 KB on a 53 MB full send, −120 KB on a 57 MB incremental), so the allowance is 0.5 % with a 16 KiB floor; a send truncated further is refused before publish (SEC-2026-C4). |
| `quota exceeded: … bytes are already stored for this key` | The receiver's quota for this key is full. Prune, or raise `QuotaBytes` on the peer entry. |
| `the receiver already holds different bytes for chunk N` | The source changed while a push was interrupted. Start a new chain (drop `--resume`). |
| `cannot unwrap the data key` | The identity being used did not encrypt this backup. Restores need the sender's own identity file (private key **and** KEK). |
| `refusing to restore: manifest is not signed` | The manifest on the receiver was modified. Restore fails loudly; re-push the source. |

## 9. Status and what comes next

Implemented and tested in this change:

- `rust/api/src/buddy/` — identity/keys, request signing and replay protection,
  the chunked AES-256-GCM envelope, the receiver store, the peer registry, the
  receiver HTTP surface and the sender client (unit and end-to-end tests that drive
  a real receiver over HTTP).
- `rust/api/src/bin/buddyctl.rs` — identity, enroll, push (dir/file/stream,
  resumable), status, backups, restore, prune.
- `rust/api/src/bin/buddy-receiver.rs` + `rust/api/Dockerfile.receiver` +
  `make buddy-receiver-image` — the standalone two-volume receiver.
- Receive side on a Naslos instance: `/api/buddy/v1/*`, `/api/buddy/status`,
  `/api/buddy/peers`, chart values, enrollment Secret, the dataset mount, and the
  UI proxy's body limit.
- **Instance-side sender and restore**: streaming `zfs send`/`zfs receive` seams in
  the agent (`/api/v1/zfs/send`, `/api/v1/zfs/receive`, `/api/v1/zfs/snapshots`),
  driven by `/api/buddy/send` and `/api/buddy/restore` (+ `verify`) on the API,
  with GUID-matched incrementals, a resumable interrupted send, an up-front
  sequence check for restores and a shortfall guard that keeps an incomplete stream
  from ever being published as the latest backup.

Next, in the order the plan calls for:

1. ~~**Backup page in the UI** — buddies, "Back up now", progress, free space and
   last-backup columns. The data plane and the API already provide all of it.~~
   **Done**: `/backups` shows the identity, schedules, live job progress,
   verify digests, a confirmation-gated restore form and the receiver status.
2. ~~**Scheduler + retention** — per-source schedule, `prune` after success, ntfy
   notification on failure.~~ **Done**: `hourly|daily|weekly` schedules with
   catch-up, `pruneKeep` on success and ntfy on success *and* failure.
3. ~~**Multi-buddy fan-out** — the same chain pushed to several receivers, with the
   last successful destination surfaced per buddy.~~
   **Done**: a schedule (or "Back up now") takes several receivers. Each destination
   gets its own job, chain and resume state, so a dead or busy buddy fails only
   itself; the entry stores the per-buddy outcome (`receiverResults`) and reports
   `ok` only when every destination stored the run. `pruneKeep` applies per
   destination, and each job sends its own notification.
4. ~~**Peer exposure** — decide between a dedicated listener and Traefik + Authelia
   for letting a peer reach `/api/buddy/v1/*` across networks (`SEC-9` keeps the
   agent's streaming endpoints in-cluster regardless).~~
   **Decided and verified: no dedicated listener.** The peer API rides the same
   Traefik ingress the UI already uses (the old UI NodePort was removed on
   2026-09-19). `/api/buddy/v1/*` stays public because a peer authenticates with
   its own Ed25519 key and cannot complete an interactive login; every
   owner-facing buddy route goes through the shared owner gate (SEC-10), so the
   same entry point serves both without weakening either. Live check with the
   gate armed: `/api/users` → `401` without the proxy secret, while `buddyctl
   enroll` + `push` through the ingress succeeded (enrolled, then `backed up
   exposure-test/data to chain 2b36eeb7…`). `SEC-9`'s constraint still holds: the
   agent's `/api/v1/zfs/*` streaming endpoints remain ClusterIP-only and never
   appear on the UI's nginx.



