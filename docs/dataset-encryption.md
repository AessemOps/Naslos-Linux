# Dataset encryption at rest (FR-ENC)

**Status:** raw-key custody, encrypted dataset create, `keystatus`, explicit
unlock and lock, passphrase-keyed datasets (create + unlock over stdin), key
rotation (`zfs change-key`, raw↔passphrase), locked-path consumer preflight for
shares and apps (FR-ENC-09), a config export that refuses to claim a full
restore, and encrypted (raw) replication are implemented
(FR-ENC-01/02/03/04/05/06/07/09/10). Key backup is the documented Secret-backup
path; the config export reports `fullRestore:false` with the `backupGaps`.
Raw Buddy sends (FR-ENC-08) and migration tooling (FR-ENC-01) remain `[OPEN]`.
The normative requirements and their markers are in
[spec.md](spec.md#312-dataset-encryption-at-rest-fr-enc).

This document records the decision the parity backlog asked for (key custody for
an unattended Talos boot), the ZFS facts the implementation must respect, the
difference from Buddy Backup's zero-knowledge model, and the rule that existing
datasets cannot be converted in place.

## Why: what encryption at rest does and does not cover

ZFS native encryption protects the **data on the disks** and **raw send
streams**: someone who steals a disk, a pool member, or a raw backup cannot read
the blocks without the dataset key. It does **not** protect against:

- a compromised node, host root, `naslos-agent`, or `naslos-api` — while a
  dataset is unlocked the key is in kernel memory and the privileged agent can
  load any key it can read;
- anyone who can read the Kubernetes Secret that holds the key (or restore the
  control plane's etcd), because a Secret is a cluster object, not a hardware
  root of trust;
- a mounted and unlocked dataset — SMB/NFS/apps read plaintext normally;
- network interception — that is TLS/Authelia, not ZFS.

So this feature is **encryption at rest**, not end-to-end encryption. The
zero-knowledge backup path remains Buddy ([FR-BUD-02](spec.md#38-buddy-backup-fr-bud));
see [Buddy vs ZFS native encryption](#buddy-vs-zfs-native-encryption).

## ZFS native encryption: the facts the design must respect

From `zfsprops(7)`, `zfs-create(8)`, `zfs-load-key(8)` and `zfs-send(8)` on the
Talos ZFS build (OpenZFS 2.4.x):

| Fact | Consequence |
| --- | --- |
| `encryption` must be set **at dataset creation** and cannot be changed afterwards | No `zfs set encryption=…`; no in-place conversion (see [Migration](#migration-existing-datasets-cannot-be-converted-in-place)) |
| `encryption=on` selects `aes-256-gcm`; explicit `aes-128/192/256-{ccm,gcm}` are valid | The allow-list is explicit; `on` is normalised to `aes-256-gcm` |
| A create needs a `keyformat` (`raw`, `hex`, `passphrase`) | `raw` (32 random bytes) is the recommended keyfile format; `hex` is not offered |
| `keylocation` can be `prompt`, `file:///absolute/path`, or an HTTP(S) URL; it can be changed later with `zfs set`/`zfs change-key` | The request must never choose it: an arbitrary path or URL is a host-file/SSRF primitive. The agent owns the location |
| With `keylocation=prompt`, a non-TTY `zfs load-key` reads the key from **stdin** | A future unlock must pass the key on stdin; never in argv, env or `-o` |
| A passphrase is 8–512 bytes and runs through PBKDF2 (default 350 000 iterations) | Passphrases are expensive to brute-force, but still need a human after every boot |
| Raw keys must be 32 random bytes regardless of the cipher | Key generation is a CSPRNG operation, not a hash of a name |
| Child datasets inherit their encryption root and **share its key**; loading the encryption root loads the inheriting children | Lock/unlock is per encryption root, not per child; creating a child with its own `encryption=` starts a new root and key |
| Encrypted datasets may not use `copies=3` | The create validator rejects that combination |
| `zfs create -p` **succeeds without applying properties when the target already exists** | A create must verify that the exact dataset is encrypted and `keystatus=available`; exit status alone is not proof |
| `zfs send -w` sends raw ciphertext and works **without the key loaded**; a non-raw send of an encrypted dataset sends plaintext, and `-p`/`-R` refuse it without `-w` or `-U` | Raw send is the only safe replication path for an encrypted source; `-U` (no-preserve-encryption) must never be used for an untrusted target |
| A received raw stream keeps the **source key** and defaults `keylocation` to `prompt` | The destination needs the same key (or passphrase) to unlock; raw replication is same-key replication, not per-site re-encryption |

`zfs change-key` can rewrap the key or change `keyformat`/`keylocation`, so key
rotation is possible later without re-sending data. It cannot turn encryption on
or off.

## Boot and key custody on Talos

The `siderolabs/zfs` extension's `zfs-service` is the only boot integration:
it waits for `/dev/zfs` and runs `zpool import -fal`; on shutdown it runs
`zfs unmount -au` and `zpool export -a`. It does **not** pass `-l` and does not
run `zfs load-key -a`. Naslos does not fork the extension (FR-STO-04), so:

- an imported pool comes back, but every encrypted dataset whose key was not
  loaded is **locked** (`keystatus=unavailable`, `mounted=no`);
- a key file in ephemeral `/run` does not exist after a reboot, so even a boot
  service that ran `zfs load-key -a` would fail until the key is restored;
- the dataset must be unlocked before its mountpoint exists for Samba, NFS,
  apps, snapshots, replication or Buddy.

That makes the unlock model a product decision, not an implementation detail.

### Decision: keyfile in a Kubernetes Secret + explicit unlock

**Recommended and recorded for FR-ENC:** each encrypted dataset gets a
generated 32-byte raw key, stored in a `naslos-dataset-key-*` Secret in the
dedicated `naslos-keys` namespace. After boot an administrator explicitly
unlocks the dataset;
there is no automatic unlock by default. A per-dataset passphrase is now
also offered for data that must survive a Secret/etcd compromise, at the cost of
a human on every boot.

| | Keyfile in a K8s Secret + explicit unlock (chosen) | Passphrase only |
| --- | --- | --- |
| Where the key lives | 32-byte raw key in a Secret in `naslos-keys`; fetched on unlock and written to an agent-owned 0600 file on host tmpfs only for `zfs load-key` | Operator's memory only; never persisted |
| Create | API generates the key, writes the Secret, then sends the key to the agent over the authenticated channel; agent creates with `keyformat=raw`, `keylocation=file:///run/naslos-keys/<id>` | Operator supplies a passphrase; `keyformat=passphrase`, `keylocation=prompt` |
| Boot on Talos | Locked after boot; one admin unlock (API fetches the Secret, agent loads the key) | Locked after boot; an operator must re-enter the passphrase |
| Unattended uptime | Good after the unlock; a future opt-in auto-unlock is possible but weakens the model | None: every reboot is an outage until a human acts |
| Scheduled snapshots / replication / Buddy | Work after unlock | Fail while locked |
| Threat model vs a Secret reader / etcd backup | Weaker: the reader can unlock | Stronger: no stored key; but the passphrase transits API/agent memory |
| Recovery | Back up the Secret; losing it loses the data | Losing the passphrase loses the data |
| Operational fit for a headless NAS | Good | Poor for shares that must come back automatically |

The chosen model is the same trust level as the secrets Naslos already keeps in
Kubernetes (Authelia, Buddy's KEK, DDNS credentials). It is a deliberate
trade-off: **explicit unlock is an authorization gate and a boot-order guard,
not protection from a cluster administrator.** The Secret must be included in
the operator's config/secret backup, or the data is unrecoverable.

### Keys live in their own namespace

The key Secrets live in a dedicated `naslos-keys` namespace, not the release
namespace. Kubernetes RBAC cannot restrict a dynamic Secret name by prefix, so
putting them beside the platform Secrets would force a broad `get`/`delete`
grant in `naslos` and let the API read the proxy, LDAP, Authelia and Buddy
Secrets. The chart instead gives the API CRUD on Secrets only in `naslos-keys`
(no `list`/`watch`; it addresses each key by its deterministic name). The
namespace carries `helm.sh/resource-policy: keep`: datasets live on the host, so
deleting the keys on uninstall would destroy the data.

The namespace is the platform's **key-custody** namespace and holds three
classes of write-only credential that only the API consumes:

| Prefix | What | Why it is here |
| --- | --- | --- |
| `naslos-dataset-key-` | 32-byte raw ZFS dataset keys | [dataset-encryption.md](dataset-encryption.md) |
| `naslos-cloud-cred-` | S3 destination access keys | [cloud-backup.md](cloud-backup.md) |
| `naslos-ddns-` | DDNS provider credentials | [dynamic-dns.md](dynamic-dns.md) |

None of them may live in the apps namespace: user apps and arbitrary Helm
charts run there and the Helm identity has `get`/`list` on Secrets in it, so a
chart can `lookup` or mount any Secret beside it. Domain / cert-manager
credentials are the exception and stay in the apps namespace, because the
Issuer rendered there references them by name.

### Implemented shape

- **Create:** the API validates the shape, checks that the exact dataset and its
  key Secret do not already exist, then generates 32 random bytes with
  `getrandom`. It writes an Opaque
  Secret named `naslos-dataset-key-<slug>-<sha256-prefix>` (a single DNS-1123
  label of at most 63 characters) with the key in
  `data.key` and the exact dataset in the `naslos.local/dataset` annotation, and
  sends the key in the JSON body over the authenticated TLS channel to the
  agent. The agent writes a 0600 file on host tmpfs, runs
  `zfs create -p -o encryption=<alg> -o keyformat=raw -o keylocation=file:///run/naslos-keys/<dataset>.key`,
  verifies the exact dataset's `encryption`, `encryptionroot` and
  `keystatus=available`, and removes the file. It refuses a dataset that already
  exists before creating, and destroys only the exact dataset it just created
  when verification fails.
- **Passphrase create/unlock (FR-ENC-05):** with `keyformat=passphrase` the API
  validates the passphrase (single line, no NUL, 8–512 bytes) and sends it once
  in the JSON body over the authenticated channel; it writes no Secret. The
  agent runs `zfs create -p -o keyformat=passphrase -o keylocation=prompt` and
  feeds the passphrase plus one `\n` to `zfs` on **stdin**, never a keyfile,
  argv, environment, `-o` property or log line. Unlock after boot re-prompts:
  `POST /api/datasets/unlock {name, passphrase}` routes to
  `zfs load-key -L prompt` on stdin. The UI states that a reboot requires
  re-entry and that a lost passphrase is unrecoverable.
- **Create failure:** the agent rolls back its own partial dataset. The API
  deletes the Secret only when the agent's dataset list confirms the exact
  dataset is absent; if it exists (or existence cannot be established), the
  Secret is kept because it may be the only key copy. A leftover Secret blocks a
  retry with an explicit 409 rather than being overwritten.
- **Unlock:** admin-only `POST /api/datasets/unlock {name}`. The API reads the
  encryption root and its Secret, then sends the key to the agent. The agent
  writes the 0600 file, runs `zfs load-key -L file:///run/naslos-keys/<root>.key <root>`,
  verifies `keystatus=available`, and removes the file. Repeated unlock is
  idempotent and does not need the key.
- **Lock:** admin-only `POST /api/datasets/lock {name}`; refused while the root
  or a descendant is mounted. The agent runs `zfs unload-key <root>` and removes
  any stale keyfile. The data stays on disk, unreadable until the next unlock.
- **Status:** `GET /api/datasets` carries `encryption`, `keystatus` and
  `encryptionRoot`; `GET /api/datasets/keystatus?name=…` is the authoritative
  single-dataset read. The pool UI marks locked datasets and offers
  Unlock/Lock buttons.
- **Destroy:** every dataset destroy (encrypted or not) requires
  `confirm=<full dataset name>`. For an encrypted subtree the API captures the
  encryption roots and their dataset GUIDs before the call, re-verifies them
  immediately before `zfs destroy`, and only after the GUID-bound destroy
  succeeds does it delete each root's Secret (crypto-shredding). A failed or
  changed dataset keeps every key.
- **Key material never** appears in argv, environment variables, `-o`
  properties, logs, error messages, API responses, or a persistent host file.
  The only transient copies are the 0600 tmpfs file used by `zfs create` /
  `zfs load-key`, the Secret payload, and the authenticated API→agent body.

## Encrypted send and receive

- **Raw send (`zfs send -w`)** is the required path for an encrypted source: it
  sends the blocks exactly as stored, works even when the key is not loaded, and
  the receiver stores ciphertext it cannot read.
- **Never `-U`/`--no-preserve-encryption`** to a target that is not fully
  trusted: it writes plaintext into the stream. A property-bearing (`-p`/`-R`)
  send of an encrypted dataset must be refused rather than silently downgraded.
- **Same-key receive:** a raw stream keeps the sender's encryption key, so the
  receiving dataset can only be unlocked with that same key/passphrase. Raw
  replication is therefore not per-site re-encryption; if independent keys are
  required, the destination must be encrypted separately and the source must be
  decrypted for the transfer (which requires the source key and exposes
  plaintext to the replicating host).
- **Incremental raw sends** require the destination to hold the raw-received
  chain; the replication GUID bookkeeping is unchanged, but the job records that
  the chain is encrypted and never mixes raw and non-raw streams.
- **Local replication (implemented, FR-ENC-07):** an encrypted source is always
  sent raw (`zfs send -w`) and the job records `raw`. OpenZFS limits what the
  receive can do, and the API encodes those limits:
  - a raw **full** stream always **creates** the destination, so the first run
    must name a dataset that does not exist (its parent must exist); the UI
    switches the destination to a free path for an encrypted source;
  - `zfs receive -F` is refused for encrypted datasets, so a full stream into an
    existing replica is refused (incrementals are fine); the same applies to a
    stale child replica in a recursive repair;
  - the replica keeps the source key, so the job claims the destination, then
    creates the source key Secret under the destination (create-only; a matching
    leftover is reused, any other existing Secret is refused rather than
    overwritten) and the agent loads it before finalizing the mount;
  - a destination whose encryption state or key differs is refused (no mixed
    chains), a recursive raw send must have a single encryption root, and a
    recursive send of a plain tree that contains an encrypted descendant (a
    filesystem or a zvol) is refused instead of streaming that child decrypted.
- **Cloud backup:** a cloud send of an encrypted source is always raw
  (`zfs send -w`); the bucket holds the same ciphertext plus sealed chunks. A
  restore needs the source dataset key (the local Secret, or the write-only
  `keyHex` on a fresh NAS) and writes a create-only replica key Secret for the
  target. See [cloud-backup.md](cloud-backup.md).
- **Buddy:** see the next section. The recommendation is that Buddy sends raw
  ciphertext for an encrypted dataset (`zfs send -w`) so the API never handles
  plaintext, then keeps its own AES-256-GCM envelope. That is a change to the
  Buddy send path and is `[OPEN]`.

## Buddy vs ZFS native encryption

| | ZFS native encryption | Buddy Backup (FR-BUD-02) |
| --- | --- | --- |
| Protects against | stolen disks/media, offline pool members, raw backups | a compromised or curious **backup receiver**, and data in transit to it |
| Key holder | the node (Secret + loaded kernel key) | the owner's KEK, never the receiver |
| Receiver can read? | yes, once it has the same key (raw receive keeps the source key) | no: it stores ciphertext and a wrapped per-chain DEK |
| Granularity | per encryption root (dataset tree) | per chain / per source, client-side AES-256-GCM |
| Boot/automation | locked until unlocked | works without mounting the source dataset as a share; needs the source readable |
| Replaces the other? | no | no |

**FR-BUD-02 is unchanged and is not weakened by this feature.** Buddy must keep
encrypting client-side before data leaves the sender; a ZFS-encrypted dataset
must not be treated as "already encrypted" for backup purposes, and the Buddy
receiver must still be unable to derive the KEK. The two layers are
complementary: ZFS protects the local disks, Buddy protects the off-site copy.

## Migration: existing datasets cannot be converted in place

`encryption` is create-only (`zfs set encryption=…` is not valid, and
`zfs change-key` only rewraps an existing key). The migration rule is therefore:

1. **Stop** every share, app mount, replication job and snapshot job that uses
   the dataset; record the current mountpoint, quota, compression and ACL
   properties.
2. **Snapshot** the source (`pool/data@pre-encryption`) and keep it for
   rollback.
3. **Create the encrypted target** (new name, own key, same properties and
   mountpoint plan) and stream the data into it: a full `zfs send` of the
   unencrypted source can be received with `-o encryption=… -o keyformat=raw
   -o keylocation=…`; incrementals follow. Receive into a *new* dataset, never
   over the old one.
4. **Verify** `keystatus=available`, the snapshot list, a sample of file
   contents and checksums (or `zfs diff`), before repointing anything.
5. **Repoint** shares/apps to the new dataset's mountpoint (share paths are
   path-based; renaming a dataset does not change Samba/NFS paths by itself).
6. **Keep the old dataset read-only** for a rollback window, then destroy it and
   its snapshots. Destroying the old copy does not securely erase blocks, and
   destroying the key Secret is irreversible (crypto-shredding).

There is **no one-click "encrypt this dataset"** and no automatic migration in
v1. A migration must be rehearsed on a scratch dataset first; it is a
data-moving operation, not a property change.

## Implemented code surface

- `rust/agent/src/zfs/encryption.rs` validates the shape, owns the 0600 keyfile,
  builds the create/load/unload argv, verifies the exact dataset and implements
  idempotent unlock/lock. `rust/api/src/dataset_encryption.rs` mirrors the
  planner, generates and validates the raw key, derives Secret names, builds the
  Secret object and parses it back with a dataset-annotation check. Both share
  the fixture `rust/testdata/dataset_encryption.txt`.
- `POST /api/datasets` with `encryption` + `keyformat=raw` creates the Secret,
  then the encrypted dataset. `POST /api/datasets/unlock`,
  `POST /api/datasets/lock` and `GET /api/datasets/keystatus` are the day-2
  routes; `DELETE /api/datasets` enforces the destroy confirmation, verifies the
  GUID, and removes the key Secret after a successful destroy.
- The agent routes are `GET /api/v1/encryption/status/<dataset>`,
  `POST /api/v1/encryption/unlock` and `POST /api/v1/encryption/lock`. They are
  behind the existing bearer-token guard.
- `keylocation` is never accepted from a request; `copies=3` with encryption,
  unknown algorithms, unknown key formats and missing `keyformat` are rejected.
  A `key`/`passphrase` dataset option is still rejected by the option
  allow-list.

### Locked-path consumer preflight (FR-ENC-09)

Because a locked dataset has no mountpoint, a share or app pointed at it would
silently expose an **empty directory** on the parent dataset: clients write into
a path that disappears when the key is loaded, and reads show nothing. The API
therefore treats a locked root as unserviceable:

- **Detection** (`rust/api/src/dataset_encryption.rs`): `locked_dataset_for_path`
  matches a host path against the agent's `Dataset` list. The match is
  component-boundary aware (`/var/mnt/tank/a` is not beneath
  `/var/mnt/tank/ab`); it first selects the **deepest** dataset covering the
  path and only then evaluates its lock state (locked when `encryption` is a
  real cipher and `keystatus=unavailable`). A nested encryption root has an
  independent key, so an unlocked child of a locked ancestor is readable and is
  not refused, while a locked child still wins over its parent. A dataset whose
  stored mountpoint is empty/`none` falls back to the platform convention
  `/var/mnt/<pool>/<relative>` so an empty mountpoint is never treated as "no
  dataset".
- **Fail closed**: when the encryption state is unknown (the agent client is
  absent or a dataset read fails) a share or app whose state cannot be verified
  is refused or withdrawn, never served. A share apply never republishes a
  config from stale flags: if the agent read fails it pushes a **reduced**
  config that omits every share whose path is on or beneath a dataset known to
  be encrypted from the last successful read, while shares on known-plain paths
  keep serving. Encryption is a create-time property, so that remembered set
  cannot be stale in the unsafe direction. The set is **unioned** across reads,
  not replaced: a read that omits a dataset (an unimported pool, a dataset
  created since the last listing) cannot erase the fail-closed basis, and an
  entry is pruned only when a successful read shows the dataset still exists
  and is unencrypted, or the dataset is gone and no share references it. If no
  successful read has ever happened (cold start) every share's lock state is
  unknown, so every share is omitted. If the reduced push itself fails, the API
  keeps a pending-apply flag and the periodic tick retries until the node
  acknowledges the config, so a lock cannot leave a share exported until a
  restart. The pending flag is set on *every* failed push, whatever its cause
  (startup, an explicit apply, a mutation or a lock-state push), not only when
  a locked flag moves. When a failed read re-renders a fail-closed config that
  is content-identical to the last config the node acknowledged and nothing is
  pending, the tick skips the redundant re-push instead of re-applying an
  unchanged config every interval. App route writes withdraw
  the route for a locked or unknown state, and the API view reports an unknown
  state as `locked: true` with `lockedReason: lockStateUnknown` so it never claims
  a withheld app is served.
- **Shares**: create/update (`POST`/`PUT /api/shares`) refuse a path on or
  beneath a locked dataset with a message naming the dataset and the Unlock
  flow. On reconcile (`apply_shares_config`, used at startup and after every
  mutation) the manager recomputes each share's transient `locked` flag and the
  Samba/Ganesha renderers skip locked shares, so neither server serves an empty
  mountpoint. A failed dataset read withdraws the shares under a known-encrypted
  dataset instead of leaving them exported (see the fail-closed bullet), and a
  failed push stays pending until the node acknowledges it (see the retry
  bullet). The flag is transient and is stripped before `shares.json` is
  written, so a restart never starts with a stale locked share and a later
  apply after the unlock restores the share automatically.
  `POST /api/datasets/unlock` and `/api/datasets/lock` re-apply the share config
  immediately after a successful key change, so the restore/withdrawal does not
  wait for a restart or a share edit; it is surfaced as `locked` on
  `GET /api/shares`.
- **Apps**: attaching a registry dataset (install/upgrade) fails closed when its
  host path is on/beneath a locked dataset, and also when the agent is
  unavailable (the state cannot be verified). Every route write
  (`apply_route`) re-checks the lock, so an exposure edit cannot recreate a
  route for a locked app between reconciles; a locked (or unknown) app has its
  Traefik route withdrawn and carries `locked`/`lockedDatasets` in its API
  view, with `lockedReason: lockStateUnknown` when no dataset can be named.
  Unlocking the dataset re-runs the app reconcile and re-applies the route.
- **Retry and periodic reconcile**: a key change runs one bounded inline
  consumer apply (5 s) and hands the rest to a single-flight background retry
  with backoff, releasing the per-root dataset guard first so a slow agent does
  not block the response or a later `change-key`/destroy. At most one retry
  chain runs at a time; a trigger that arrives while it is running only sets a
  dirty flag so the chain repeats once more instead of spawning another, so a
  slow agent cannot multiply the full reconcile once per tick. The single-flight
  slot is released by a Drop guard, so a panicking or aborted coordinator cannot
  leave it claimed forever and silently block every later trigger. A lightweight
  key-state reconciler runs every 60 s (`ENCRYPTION_RECONCILE_SECONDS`) from
  `main`: it reads the lock state once, re-applies the shares config only when a
  share's locked flag actually changed or a previous push is still pending, and
  skips a fail-closed re-render whose content already matches the last
  acknowledged config (so a persistently failing dataset read does not re-apply
  an unchanged config every tick), and
  withdraws or restores only the app routes whose withheld state changed
  (through `apply_route`). The full startup route
  reconcile (release backfill, Helm discovery, NetworkPolicy pruning, DNS) runs
  at startup only, never on the tick. The dashboard's `zfs.lockedDatasets` list
  is carried over on a transient agent read failure so the banner does not
  vanish while datasets are still locked, and the agent-read warning is logged
  on a state transition rather than every collection.
- **Dashboard**: `GET /api/dashboard` carries `zfs.lockedDatasets`, and the
  dashboard renders an "N datasets locked — Unlock" banner linking to the
  owning pool's page, where the existing Unlock button lives.

### Key rotation and key backup (FR-ENC-10)

- `POST /api/datasets/change-key {name, keyformat}` rotates an encryption
  **root**'s wrapping key with `zfs change-key`; data is not re-encrypted. A
  non-root dataset, a locked dataset, and missing/mismatched material are
  refused.
  - `keyformat=raw`: the API mints a fresh 32-byte key. To survive a crash
    between the ZFS call and the Secret write, the new key is first staged
    beside the old one in the dataset's Secret (`data.keyNext`), then
    `change-key` runs, then the Secret is promoted to `data.key=new`. Because
    `zfs change-key` can apply the new key even when the call errors or times
    out, a failed rotation keeps **both** keys (`data.key` + `data.keyNext`)
    rather than restore/delete one it cannot prove unused; the dataset reports
    `reconciliationRequired: true`. Unlock reconciles: it tries `data.key` then
    `data.keyNext` and promotes whichever ZFS accepts, so a crashed rotation
    recovers on the next unlock. A rotation refuses to restage over an
    unreconciled `data.keyNext` until the dataset is locked and unlocked. The
    whole sequence is serialized per root, so concurrent rotations cannot leave
    the Secret holding a different key than ZFS uses. The new key and the old
    key never appear in a log, error or API response.
  - `keyformat=passphrase`: the operator supplies the new passphrase once; the
    agent feeds it to `zfs change-key` on stdin (`keylocation=prompt`) and
    writes no file. Any stale raw-key Secret for that root is deleted; if that
    delete fails the response is a `502` with `staleSecretRemoved: false` and an
    error naming the Secret, not a clean `200`, because the no-Secret contract
    is broken until it is removed.
- **Key backup is the Secret backup**, not the config export. The encrypted
  dataset key lives in the `naslos-keys` namespace; back it up with the rest of
  the cluster Secrets (and the Buddy identity/KEK). The system-config export
  never reads or contains a Secret and reports `fullRestore: false` with the
  `backupGaps` (encrypted dataset keys first among them), so it must not be
  treated as a disaster-recovery snapshot. A lost raw key Secret, or a lost
  passphrase, makes the data unrecoverable.

## Promoting encrypted clones

`zfs promote <clone>` moves the ZFS encryption root to the promoted dataset.
The API's key custody names the Secret after the encryption root
(`naslos-keys/<root>`) and annotates it with the root GUID
(`dataset_encryption.rs`), so a promote of an encrypted clone would leave the
Secret named for the old root. The next boot/unlock would then fail with "key
Secret is missing" even though ZFS and the Secret still hold the same key.

For 1.0 `POST /api/datasets/{name}/promote` **refuses an encrypted clone**
with an actionable `409` (destroy and re-clone from an unencrypted parent, or
promote manually with the documented key migration). A ZFS promote that moves
an encryption root MUST migrate the Secret name and annotation atomically
before the route is enabled. **[OPEN]** — Secret migration on promote.

## Open work for full implementation

| Area | Requirement | Status / remaining work |
| --- | --- | --- |
| Key custody | FR-ENC-03 | **Implemented** (API CSPRNG generation, Secret in `naslos-keys`, 0600 tmpfs file, no-log/no-argv tests, zeroized `RawKey`) |
| Unlock/lock | FR-ENC-04 | **Implemented** (explicit admin routes, idempotence, mounted refusal, boot lock state) |
| Passphrase option | FR-ENC-05 | **Implemented** (stdin transport through the agent runner, one-time entry in the UI, no-persistence tests) |
| Status/UI | FR-ENC-04 | **Implemented** (`encryption`/`keystatus`/`encryptionRoot`, keystatus route, pool UI Unlock/Lock) |
| Create atomicity | FR-ENC-06 | **Implemented** (Secret-first ordering, exact-dataset verification, agent rollback, safe Secret cleanup) |
| Encrypted send | FR-ENC-07 | **Implemented** (raw-only local replication, destination created by the first raw send, same-key Secret copy, unlock-before-mount, mixed-chain refusal, single-root rule) |
| Buddy raw send | FR-ENC-08 | `[OPEN]`: decide and implement `-w` for encrypted sources without changing the receiver's zero-knowledge guarantee |
| Cloud raw send | FR-REP-11/12 | **Implemented**: encrypted sources always send raw; restore requires the dataset key and the bucket never holds plaintext |
| Shares/apps | FR-ENC-09 | **Implemented**: share/app preflight refuses a path on/beneath a locked root and reconcile skips it (with a visible `locked` status), auto-restoring on unlock; an unknown state fails closed (route withdrawn, app reported `lockedReason: lockStateUnknown`, share apply pushes a reduced config that omits shares under a known-encrypted dataset and every share on a cold start, and a failed push is retried until acknowledged); a lightweight 60 s key-state tick re-applies only what changed (or is pending), with a single-flight background retry; dashboard shows "N datasets locked"; destroy confirmation and key deletion are implemented |
| Key rotation/backup | FR-ENC-10 | **Implemented** (`zfs change-key` raw↔passphrase via `POST /api/datasets/change-key` with a crash-safe staged Secret; key backup is the documented Secret backup, and the config export reports `fullRestore:false` with `backupGaps`) |
| Migration tooling | FR-ENC-01 | `[OPEN]`: optional guided create+send/receive migration; never an in-place conversion |
