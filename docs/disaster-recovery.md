# Disaster recovery

This page is the end-to-end recovery story: from a **fresh install** to a
**config import**, then **pool import**, then a **cloud restore**, plus what the
config export deliberately does **not** contain (secrets) and how each secret is
recovered. Normative requirements are FR-CFG-08 in
[`spec.md`](spec.md#315-system-config-exportimport-fr-cfg); routes are in
[`api.md`](api.md). For the plain-language walkthrough see
[user-guide.md](user-guide.md#recovery-and-disaster-recovery).

## What a config backup is, and is not

Naslos has two very different recovery artifacts. Neither replaces the other.

| Artifact | What it holds | What it is for |
| --- | --- | --- |
| **Config export** (`/api/system/config/export`) | Declarative application records: shares, schedules, domains, DDNS, apps (secret values redacted), dataset registry, API-owned node settings | Recreating the *policy* of the node |
| **Installer recovery ZIP** | `talosconfig`, machine config, Talos secrets, `kubeconfig`, schematic/ISO facts | Rebuilding a lost control plane (FR-INSTALL-08 / FR-CFG-05) |

The config export is **not** a disaster-recovery snapshot: it always reports
`fullRestore: false` and a non-empty `backupGaps`. It never contains a secret,
and it never reads a Kubernetes Secret or the Buddy identity/KEK file. The
scheduled config backup (below) adds durability and a restore path, but it still
restores *configuration*, not data or credentials.

## Scheduled config backup (FR-CFG-08)

Settings → **Backups** → **Disaster recovery** configures:

- a **cadence** (hourly / daily / weekly, `HH:MM` or `Day HH:MM` in UTC) and a
  **`keep`** count per target;
- one or more **cloud destinations** (an existing S3-compatible destination);
- optionally one or more **Buddy receivers** (buddy base URLs).

A Buddy target is a base URL, and the receiving peer authorizes this node's
key for the source name `naslos-dr-config` (the sealed payload's kind is
`naslos-config`, which a receiver running the same release accepts) (the same zero-knowledge envelope as
a normal Buddy backup). On the receiver, that name must be inside the peer's
`allowedSources` (for example `["naslos/", "naslos-dr-config"]`), or the push is
refused with `not allowed to write naslos-dr-config`; the built-in self peer
created by an earlier drill only allows `naslos/`, so widen it before enabling a
Buddy DR target.

The schedule and targets are stored in the API-owned node settings
(`dr` section, schema v2). Enabling validates the cadence, the `keep` range
(1..=100), at least one target and every named cloud destination **before**
anything is persisted or any Secret is read, so a rejected save changes nothing.
A disabled section saves with no targets, and a destination that was deleted is
kept as a warning (so you can disable the schedule or clear the stale id) rather
than blocking the save; enabling with a missing target or destination is
refused, so a schedule cannot be saved in a state where every run fails.

Each run:

1. builds the secret-free config export;
2. **seals** it with the cloud key hierarchy exactly like a cloud backup chunk
   (a per-chain DEK the node identity's KEK wraps) — the remote copy is never
   plaintext at rest;
3. for a **Buddy** target, reuses the existing Buddy sealing and Ed25519
   signing, so the peer stores ciphertext it cannot read (FR-BUD-02 holds);
4. keeps `keep` copies per target by whole lineages;
5. records the last run status and per-target outcome, and **audits** the run.

Only the health watcher raises the existing `backup_failure` alert event, and
only after a consecutive-failure hysteresis threshold (two runs by default),
re-arming on the next success, so one transient receiver outage does not page the
operator and there is no duplicate alert. If the run-state write itself fails
(a read-only or full settings volume), the scheduler backs off instead of
re-running every target each tick, and a failed run that cannot be recorded
still raises one alert so it is never silent.

"Back up now" runs every target immediately, regardless of the schedule slot
(a disabled schedule is refused with a clear message), and reports the real
per-target result so you can retry a failure at once. Runs are serialized: a
manual run while one is already in flight is refused. A manual run is audited
as manual and does not count toward the scheduled-failure hysteresis.
**Restore** lists the remote backups, unseals the one you pick, and feeds it
into the same config import dry-run / apply flow the JSON upload uses — so you
can preview before applying. A restore that only applied part of the plan is
reported as such.

## Recovery runbook (end to end)

### 1. Fresh install

Install Talos and the Naslos pack on the new node (see
[`deployment.md`](deployment.md)). Bring the UI up at the node's address. Do not
create shares, domains or apps yet; the import recreates them.

### 2. Restore the installer material (control plane)

If the node was lost, rebuild it from the **installer recovery ZIP** first
(`talosconfig`, machine config, Talos secrets, `kubeconfig`). This is the only
material that can recreate the control plane; the config export cannot. Do this
before step 3 so the new API is the one you import into.

### 3. Config import

Two routes, both admin-only and audited:

- **From a downloaded export (API)**: download with
  `GET /api/system/config/export`, then submit it to
  `POST /api/system/config/import` (dry run by default; add
  `?apply=true&confirm=apply` to write). There is no file-upload control in the
  UI for a downloaded export; the route is admin-only and audited.
- **From a scheduled backup (UI)**: Settings → Backups → Disaster recovery →
  **Restore** → choose a remote backup → **Dry run**, review, then **Restore**.

The import is declarative: it creates/updates records, never deletes one absent
from the document, never writes a Secret and never installs an app. Records that
need credentials are listed in `requiresCredentials`; app records are reported
skipped with the reinstall follow-up (FR-CFG-06). Re-enter credentials through
the normal endpoints (see "Secrets" below).

### 4. Pool and data import

Configuration comes back first; data comes back from the ZFS side:

- If the pools survived (the disks moved with the node), import/attach them in
  Pools, then re-apply shares so Samba/NFS serve the restored paths
  (`POST /api/shares/apply` — the import never pushes share config for you).
- If the pools must be recreated, create or import a pool first (**Storage**/
  **Pools**), then restore from the **cloud restore** (into a **new** dataset;
  never in place) or the **Buddy restore** (into a new or existing dataset; an
  existing destination is snapshotted and overwritten) in that pool, then
  register the recovered dataset and point the share at it. Both restores need
  a pool/parent dataset already present.

### 5. Cloud restore (data)

Cloud backup stores sealed chains per dataset/source. To restore one:

1. Settings → Backups → **Cloud backup**, pick the destination and source;
2. restore into a new dataset (the API preflights every object, then streams one
   link at a time and asserts the GUID after each receive);
3. re-create the dataset registry entry (or import it) and point the share at
   the restored path.

The scheduled config backup's own restore uses the same sealing primitives, so a
config restore and a dataset restore need the same identity + KEK (see below).

## What is NOT in the export, and how each secret is recovered

The export contains **no secrets** (FR-CFG-03). Each item below must be kept
out of band; the UI's **Buddy identity and KEK escrow checklist** tracks that you
have done so (per-item acknowledgement is persisted in the node settings).

| Secret / material | Why it is not exported | How to recover it |
| --- | --- | --- |
| **Buddy identity** (`buddy-identity.json`) | It is private key material | Restore the file from your off-node copy. Without it, existing Buddy/cloud backups cannot be unsealed. |
| **Buddy KEK Secret** | It unwraps every backup DEK | Restore the Kubernetes Secret from your off-node copy. Losing it makes sealed backups unrecoverable. |
| **Cloud key hierarchy root** (dataset encryption keys) | Raw dataset keys are never exported | Restore the `naslos-keys` Secret(s) from your off-node copy, or re-enter keys when prompted on restore. |
| **Installer recovery ZIP / `talosconfig`** | It is bootstrap PKI, not app config | Restore from your off-node copy; it is the only way to rebuild a lost control plane. |
| Provider credentials (cloud, DDNS, domains) | The export never contains credential values | Re-enter them through the existing provider/destination endpoints; imported records are created without credentials and listed in `requiresCredentials`. |
| Secret app values | The catalog's secret-marked keys are redacted | Re-enter them in the app's values after reinstalling the app. |

Tick each escrow item in the UI once the off-node copy exists. The
acknowledgements live in the node settings (not in the export), so they survive
a browser reset on this node — but they are reminders, not backups.

## Proving it works (drill)

A safe drill, never run against production from a workstation:

1. On a scratch node, configure a preview cloud bucket and/or a scratch Buddy.
2. Save a schedule, press **Back up now**, confirm every target reports `ok`.
3. **Restore** a backup with **Dry run**; the report must match the running
   config. Then **Restore** (apply) on the scratch node only.
4. Confirm the sealed objects are ciphertext (they do not contain the export
   plaintext) and that a different identity cannot unseal them.
