# Storage & ZFS

ZFS is Naslos's primary filesystem. Pools are created and managed by the
privileged **naslos-agent** (a DaemonSet) because they live outside Talos's
volume system. Talos's own `UserVolumeConfig` only supports ext4/xfs/btrfs and
has no apply path in Naslos today, so it is not exposed (the `/api/volumes`
stub was removed in PF-M8).

## Who does what

| Layer | Actor | Responsibility |
| --- | --- | --- |
| Disk discovery | `naslos-api` `talos.GetDiscoveredVolumes` | `talosctl get discoveredvolumes` |
| Topology advice | `talos.VolumeAdvisor` | Recommends `single/mirror/raidz1/raidz2/raidz3` |
| Pool/DS/snapshot ops | `naslos-agent` (`chroot /host zpool/zfs`) | Actual creation, status, destroy, import/export |
| Health monitoring | `naslos-agent` | Parses `zpool status` + `zpool iostat` into structured data |
| Pool import | `naslos-agent` | `zpool import` (dry-run) to list; `zpool import -f` to import |
| Boot import | `zfs-service` (Image Factory extension) | `zpool import -fal` at boot |
| Volumes for K8s | local-path provisioner (only) | App/PVC storage; ZFS LocalPV is not installed |

## Pool creation (what actually runs)

```
zpool create -f
  -o ashift=12 -o mountpoint=/var/mnt/<pool> -o xattr=sa
  -o compression=zstd -o acltype=posix -o atime=off
  -o dnodesize=auto -o relatime=on -o recordsize=128K
  -o special_small_blocks=0 -o com.sun:auto-snapshot=false
  -O aclmode=restricted
  <pool> [mirror | raidz1 | raidz2 | raidz3] <disks...>
zfs set context=none fscontext=none defcontext=none rootcontext=none <pool>
```

Highlights:

- Every disk is **wiped first** (`wipefs --all`) to clear foreign signatures
  (e.g. `com.sun:auto-snapshot` or Samba/NFS props from another NAS OS).
- `ashift=12` → 4K sector alignment, `compression=zstd`, `xattr=sa`,
  `acltype=posix`, `atime=off` are the NAS best-practice set. OpenZFS stores
  and reports `acltype=posix`; `posixacl` is only an input alias for `zfs set`
  (and `noacl` an alias for `off`).
- `aclmode=restricted` is forced for SMB compatibility.
- SELinux contexts are disabled on the pool — a Talos requirement.

## Topology advisor

`VolumeAdvisor.Recommend(disks)` filters out system disks, then:

| Usable disks | Recommendation |
| --- | --- |
| 0 | error (“no disks provided”) |
| 1 | `single` — no redundancy |
| 2 | `mirror` — capacity of the smallest disk |
| 3–5 | `raidz1` — single parity |
| 6–10 | `raidz2` — double parity |
| 11+ | `raidz3` — triple parity |

## Pool health

`GET /api/volumes/zfs/{name}` (and `/api/volumes/zfs/{name}/health`) returns
structured health data parsed from `zpool status` and `zpool iostat`:

```json
{
  "name": "tank",
  "state": "ONLINE",
  "scan": "scrub repaired 0B in 00:01:23 with 0 errors",
  "errors": "No known data errors",
  "config": [
    {
      "name": "tank", "state": "ONLINE",
      "read": "0", "write": "0", "cksum": "0",
      "devices": [
        { "name": "mirror-0", "state": "ONLINE", "devices": [
          { "name": "/dev/sda", "state": "ONLINE", "read": "0", "write": "0", "cksum": "0" },
          { "name": "/dev/sdb", "state": "ONLINE", "read": "0", "write": "0", "cksum": "0" }
        ]}
      ]
    }
  ],
  "ioStats": { "readOps": "12", "writeOps": "345", "readBW": "1.2K", "writeBW": "45.6K" }
}
```

The device tree preserves indentation: top-level vdevs (mirror, raidz, cache)
nest their child disks under `devices`. The UI renders this on the
**Pool Health** page (`/pools/{name}`) with color-coded state badges.

## Replacing a disk (FR-STO-16)

A failed or failing member is replaced from the pool page; no terminal is
needed. `zpool status` is parsed into the vdev tree, and each row offers the
actions valid for its state:

| Vdev state | Actions |
| --- | --- |
| `FAULTED`, `UNAVAIL`, `REMOVED`, `DEGRADED`, `OFFLINE` | **Replace disk** |
| `ONLINE` | **Offline** |
| `OFFLINE` | **Online** |
| member of a top-level `mirror-N` | **Detach** (and **Attach disk** on the mirror) |
| a single-disk (stripe) vdev | **Attach disk** (converts it to a mirror) |

**Replace disk** picks a free whole disk (or replaces in place in the same
slot) and runs `zpool replace`; ZFS copies the pool's data and starts a
resilver. **Attach disk** runs `zpool attach` and also starts a resilver;
**Detach** removes a mirror leg. Replace, attach and detach require typing the
pool name, and the API routes are admin-only and audited.

Guards are shared with pool create/add-vdev: every new disk must be a whole
disk under `/dev`, must belong to no pool (active or **exported**) and must not
be mounted or held. A hot spare of the same pool is exempt from that guard (it
is both a pool member and ZFS-labelled) and may be consumed by a replace: the
API resolves an `AVAIL` spare from the agent's own `zpool status`, never from
the caller, and refuses an `INUSE` spare.
The agent never trusts a caller-supplied vdev/target: it resolves the member
from `zpool status`, and runs `zpool` argv-only (no shell). A RAIDZ vdev is
never "attached to" here — that is the expansion action (FR-STO-12). A scrub,
resilver or expansion in flight refuses attach/detach and a replace waits for
an expansion.

### Resilver progress

While a replace or mirror attach rebuilds, `zpool status` prints a `scan:`
block. The agent parses it into `scanStatus` on the pool health response:

```json
{
  "scan": "resilver in progress since ...",
  "scanStatus": {
    "function": "resilver",
    "state": "in progress",
    "inProgress": true,
    "percent": "35.20",
    "rate": "171M/s",
    "remaining": "00:42:00",
    "detail": "resilver in progress since ... 35.20% done"
  }
}
```

A finished replace/attach resilver prints `scan: resilvered …`, which the
agent reports as `function: "resilver"` and `state: "completed"`; a canceled or
paused scan, and `none requested`, yield no `scanStatus`. The pool page shows
this as a progress card. The pool stays usable during a resilver; do not remove
the new disk or reboot the node.

### Drill: replacement through the product API

Talos has no host shell, so the drill runs on the node itself without one:
pool **create/destroy** are the only raw `zpool` steps, run inside the
privileged **agent pod** (which chroots `/host`); every lifecycle step goes
through the real **API** with `curl` from the **terminal pod** carrying the
proxy headers. Use a throwaway file-backed pool under a host path the agent can
see.

> The agent's host root is mounted **Bidirectional** (chart gotcha: a
> `HostToContainer` bind made chroot-created mounts invisible to the host). The
> files live under the datasets root `/var/mnt`, which both the agent and the
> terminal see, so `zpool status` prints a member path the API accepts.

```sh
# Names/placeholders only; substitute your own. Set these once on the workstation.
NS=naslos
WNS=naslos-privileged
SECRET=$(kubectl -n "$NS" get secret naslos-proxy -o jsonpath='{.data.secret}' | base64 -d)
BASE="http://naslos-api.${NS}.svc:8080"

# 1. Create a file-backed mirror INSIDE the agent pod (only raw zpool step).
AGENT=$(kubectl -n "$WNS" get pod -l app.kubernetes.io/name=naslos-agent -o name | head -1)
kubectl -n "$WNS" exec "$AGENT" -- sh -c '
  chroot /host sh -c "
    mkdir -p /var/mnt/drill &&
    truncate -s 1G /var/mnt/drill/d1.img /var/mnt/drill/d2.img &&
    zpool create drill mirror /var/mnt/drill/d1.img /var/mnt/drill/d2.img
  "'

# 2. Every lifecycle step runs through the API, from the terminal pod.
TERM=$(kubectl -n "$WNS" get pod -l app.kubernetes.io/name=naslos-terminal -o name | head -1)
api() {  # api METHOD PATH [JSON]
  kubectl -n "$WNS" exec "$TERM" -- sh -c "
    curl -sk -X \"\$0\" \"$BASE\$1\" \
      -H 'Content-Type: application/json' \
      -H 'Remote-User: drill-admin' \
      -H 'Remote-Groups: naslos_admins' \
      -H 'X-Naslos-Proxy-Secret: $SECRET' \
      \${2:+-d \"\$2\"}" "$@"
}

# Offline a leg -> the pool becomes DEGRADED (OFFLINE leg, no data loss).
api POST /api/volumes/zfs/drill/offline '{"disk":"/var/mnt/drill/d2.img"}'
api GET  /api/volumes/zfs/drill | grep -E '"state"'      # -> DEGRADED

# Bring it back online.
api POST /api/volumes/zfs/drill/online  '{"disk":"/var/mnt/drill/d2.img"}'
api GET  /api/volumes/zfs/drill | grep -E '"state"'      # -> ONLINE

# In-place replace (the slot already holds a disk): starts a resilver.
api POST /api/volumes/zfs/drill/replace \
  '{"old":"/var/mnt/drill/d2.img","new":"","confirm":"drill"}'
# Poll health: watch scanStatus inProgress/percent, then ONLINE.
api GET  /api/volumes/zfs/drill | grep -A7 '"scanStatus"'

# 3. Tear down in the agent pod (only other raw zpool step).
kubectl -n "$WNS" exec "$AGENT" -- sh -c '
  chroot /host sh -c "
    zpool destroy drill &&
    rm -f /var/mnt/drill/d1.img /var/mnt/drill/d2.img && rmdir /var/mnt/drill
  "'
```

The `scanStatus` block the API returns while the replace resilvers:

```json
{
  "scanStatus": {
    "function": "resilver",
    "state": "in progress",
    "inProgress": true,
    "percent": "35.20",
    "rate": "171M/s",
    "remaining": "00:42:00"
  }
}
```

A canceled/paused/none-requested scan yields **no** `scanStatus` (never a
misleading "completed").

**Coverage note.** File-backed vdevs are not whole `/dev` disks, so the
FR-STO-08 disk-selection guard correctly **refuses a *new*-disk replace and
`attach`/`detach`** through the API. Those paths (replace-with-a-new-disk,
attach, detach) are therefore covered by the **unit/integration tests** listed
in FR-STO-16, not by this drill. The drill exercises the full API path for
`offline`, `online` and **in-place** `replace` plus the parsed `scanStatus`.

## Import existing pools

Pools that already exist on disk but are not currently imported can be discovered
and imported:

| Method | Path | Description |
| --- | --- | --- |
| GET | `/api/volumes/zfs/import` | List importable pools (name, state, topology, disks) |
| POST | `/api/volumes/zfs/import` | `{"name":"tank"}` imports one; `{"all":true}` imports all; add `force:true, confirm:"<name>|all"` for a forced import |

The agent runs `zpool import` (dry-run) to list candidates, then
`zpool import -N <name>` (or `zpool import -N` for all) to import without
mounting. It enumerates the stored mountpoints, remaps every dataset to
`/var/mnt/<pool>/…`, and mounts each dataset deliberately. `zpool import -f` is
never automatic: it requires the explicit `force` + `confirm` pair because it
can take over a pool another node still serves. Already-imported pools are
excluded from the list.

The UI offers **Import Pool** on the `/pools` page: a modal shows each importable
pool's name, topology (Mirror/RAIDZ1/etc.), state, and member disks with a
per-pool Import action.

## Disk health

`GET /api/disks/health` merges the Talos disk inventory with per-disk SMART
health from the privileged agent and the vdev state/error counters from
`zpool status`. SMART health reads are read-only and standby-safe; a
virtio/USB/RAID disk without SMART is reported as unavailable while its ZFS
state stays visible. Scheduled short/long self-tests run per disk through the
agent and their last results are shown here (FR-DHK-07).
See [operations.md](operations.md#disk-health) for thresholds, self-test
scheduling and replacement guidance.

## Datasets & snapshots

The agent exposes dataset and snapshot operations:

- `GET/POST /api/v1/datasets/{pool}`, `DELETE /api/v1/datasets/{pool}/{name…}`
- `GET/POST/DELETE /api/v1/snapshots/{dataset}` (`?paths=true` returns full
  `dataset@snap` paths; `DELETE ?name=` destroys one snapshot)

Datasets are how shares get structured sizes/quota boundaries and are the unit
of snapshots (`zfs snapshot pool/ds@name`). Every dataset delete in the pool
page asks the operator to type the dataset name; `DELETE /api/datasets` carries
`confirm=<dataset name>` only after that prompt (FR-STO-09), for plain and
encrypted datasets alike. Shares previously used AFP/Time
Machine; the modern path is SMB + `fruit` VFS (see [shares.md](shares.md)).
Snapshots that should appear as SMB previous versions must be named
`naslos-YYYY-MM-DD_HH-MM-SS` (UTC); scheduled snapshots use that format, and
see [shares.md](shares.md#shadow-copies-previous-versions).

### Dataset lifecycle (FR-STO-17…20)

`Datasets` (`/datasets`) edits and snapshots an existing dataset. The API routes
take the full `pool/name` in a single path segment (URL-encode `/` as `%2F`),
except the existing collection routes:

| Route | Operation |
| --- | --- |
| `PUT /api/datasets/{name}` | Set `compression`, `recordsize`, `atime`, `quota`, `refquota`, `reservation`, `special_small_blocks`, `snapdir`. Nothing else is accepted; create-only properties (`encryption`, key material, `mountpoint`, `canmount`) cannot be edited |
| `GET /api/datasets/{name}/snapshots` | List snapshots with `creation`, exact `usedBytes`/`referencedBytes`, `holds`, `schedule`/`scheduleOwned` and `clones` |
| `POST /api/datasets/{name}/snapshots` | Create a manual snapshot `{name}` |
| `DELETE /api/datasets/{name}/snapshots/{snapshot}?confirm=<dataset>@<snapshot>` | Destroy one snapshot after typing the full `dataset@snapshot`; refused while a hold or clone exists |
| `POST …/snapshots/{snapshot}/hold`, `…/release` | Add or remove a validated hold tag `{tag}` |
| `POST /api/datasets/{name}/rollback` | `{snapshot, confirm:<exact snapshot name>, destroyNewer?, acknowledgeWriters?}` |
| `POST /api/datasets/{name}/clone` | `{snapshot, target}`: a new dataset in the same pool |
| `POST /api/datasets/{name}/promote` | Promote a clone so it no longer depends on the origin snapshot |

The agent validates every value again and builds argv-only `zfs set`,
`zfs snapshot`, `zfs hold`/`release`, `zfs clone`, `zfs promote` and
`zfs rollback` commands; the API never shells out. A scheduled snapshot is
created **and tagged in one** `zfs snapshot -o user:naslos:schedule=<id>` call
while holding the dataset mutation lock, so a rollback can never observe a
newer untagged snapshot or destroy one created between its pre-check and the
actual `zfs rollback`. Every route is admin-only
and audited. A locked encrypted dataset (FR-ENC-09) is refused with the same
unlock hint shares and apps use.

Rollback uses the existing VM/Buddy `zfs rollback` path. Without
`destroyNewer:true` it refuses when a newer snapshot exists and names them;
with it, a newer snapshot that is schedule-owned, held or cloned is still
refused and listed, so a rollback can never silently drop a schedule's
retention point or a holder's recovery point. The VM restore and Buddy
recovery callers keep the old `-r` behaviour explicitly. A rollback refuses
only live writers: a running VM (or an unverifiable supervisor) points at the
VM snapshot-restore route, a running replication/cloud job is always refused,
and an enabled serving share or app-attached registry dataset needs explicit
`acknowledgeWriters:true` (disabled or locked shares are not writers; an
unloaded registry fails closed). Snapshot destruction does not use this guard,
because removing a recovery point cannot corrupt live data.

**Protection coverage is the schedule property, holds and the ZFS `clones`
property only.** Replication snapshots (`naslos-rep-…`) and Buddy send/restore
snapshots are identified by name/convention, not by `user:naslos:schedule`, so
`destroyNewer:true` can remove an incremental replication base or a Buddy
recovery point. Do not use `destroyNewer` on a dataset that is a replication
source/destination or a Buddy send/restore target; the default
(`destroyNewer:false`) refuses any newer snapshot and is safe. Tagging those
snapshots for the same predicate is tracked as follow-up work.

**Encrypted datasets cannot be promoted.** `zfs promote` moves the encryption
root, but the dataset key Secret is still named and annotated for the old root,
so unlock after reboot would fail. The API refuses promote for an encrypted
clone with an actionable message; see
[dataset-encryption.md](dataset-encryption.md#promoting-encrypted-clones).

### Scheduled snapshots and scrubs (FR-STO-10/11)

`Pools → <pool>` owns the maintenance schedules:

- **Snapshot schedule** (per dataset): `GET|POST|DELETE /api/storage/schedules`
  with `kind: "snapshot"`. Cadence is hourly/daily/weekly in UTC, with an
  optional `recursive` flag (`zfs snapshot -r`) and `keep` retention (0 = keep
  all, max 1000). At most one enabled schedule may cover a dataset: exact
  duplicates and recursive ancestor/descendant overlaps are refused, while a
  disabled duplicate is allowed. A 0.6.0 store with overlapping enabled
  schedules is migrated on load: the first in id order stays enabled and the
  rest are disabled with an explanatory `lastError`. Every run creates
  `naslos-YYYY-MM-DD_HH-MM-SS` (UTC, the `vfs_shadow_copy2` format) and records
  the owning schedule in each snapshot's `user:naslos:schedule` property in the
  same `zfs snapshot -o` call, so a current agent has no untagged window. An
  older agent that ignores the field is verified and falls back to the property
  write; if ownership still cannot be proven, the run best-effort removes the
  snapshot and records a non-retryable failure. Retention deletes only snapshots
  whose
  property matches that schedule's id, keeping the newest N per dataset.
  User-created snapshots are never touched. For one release after 0.6.0,
  property-less legacy `naslos-auto-<schedule>-…` names are still recognised as
  owned so old schedules do not orphan their snapshots.
- **Scrub schedule** (per pool): `kind: "scrub"`, daily or weekly only, plus
  **Scrub now** (`POST /api/volumes/zfs/{pool}/scrub`). The manual route answers
  `409` when `zpool status` reports a scrub or resilver already running; a
  scheduled run records `skipped` (or leaves its own in-flight result in place)
  instead of starting a second scrub. The agent runs only
  `zpool scrub <validated pool>`, and the schedule's result is read from the
  finished `scan` line (`ok` only with zero errors).

Schedules and their last/next-run state persist on the state volume
(`/var/lib/naslos/storage-schedules.json`, `api.storageSchedulesFile`), and a
run missed while the API was down fires once at startup. A run that cannot
reach the agent keeps its due time and is retried on the next tick, so an
upgrade does not consume a daily or weekly snapshot.

### Local replication (FR-REP)

`POST /api/replication/send` copies a source dataset to a destination dataset
on the **same node** as an async job (`202 {jobId}`), with
`GET /api/replication/jobs[/{id}]` for progress and
`DELETE /api/replication/jobs/{id}` to cancel. The `/replication` page creates a
pair from two existing datasets, shows running jobs with live progress and a
cancel action, and keeps the last finished jobs with their result. The API
creates a `naslos-rep-<pair token>-<UTC>-<random>` snapshot when none is
supplied and pipes the agent's `zfs send` stream into `zfs receive`;
`recursive` uses `zfs send -r` (descendants, no property propagation).

- Both datasets must already exist (the destination is never created
  implicitly), and identical or nested paths are refused. The exception is an
  encrypted source: the first raw send creates the destination, so it must not
  exist then (its parent must exist) and later runs target that existing replica.
- Incremental vs full is chosen from the newest **snapshot GUID** the source and
  destination share, not from snapshot names.
- An encrypted source is always sent **raw** (`zfs send -w`) and the job reports
  `raw`; `-U` and plaintext sends are refused. OpenZFS constraints shape the
  receive: a raw full stream creates the dataset and `zfs receive -F` is refused
  for encryption, so a full send into an existing replica is refused (a stale
  child replica in a recursive repair is refused the same way). The replica
  keeps the source key, so the job claims the destination, creates the source
  key Secret for it (create-only; a matching leftover is reused, a foreign one
  is refused and never overwritten) and the agent loads it (`zfs load-key` from
  a 0600 tmpfs file) before finalizing the mount; the key never enters argv or a
  log. A destination whose encryption state or key differs is refused, a
  recursive raw send must have one encryption root, and a recursive plain send
  over a tree with an encrypted descendant (filesystem or zvol) is refused
  rather than decrypted. The zvol listing carries `encryption`/`encryptionroot`,
  so the recursive gate needs no per-volume round trip; a listing without those
  columns (an older agent) falls back to the per-volume status route, which
  fails closed.
- Every receive uses `-u` and excludes exactly `mountpoint`, `canmount`,
  `sharenfs` and `sharesmb` from the stream (`-x`). The policy is deliberate:
  the first two would let a peer choose this node's host paths or hide a
  dataset from the mount pass; the last two would create an export the share
  store and the export canaries never saw. Every other streamed property
  (compression, quota, recordsize, …) describes the data and is kept.
- After a successful receive the agent sets `/var/mnt/<pool>/…` as the root
  mountpoint, enumerates the **received tree** with a scoped
  `zfs list -H -o name,mountpoint,canmount -r <dataset>`, remaps each child to
  `/var/mnt/<pool>/…` and mounts every dataset explicitly. A recursive
  receive that mounted only the root would leave child writes in shadow
  directories under the root's mountpoint; `zfs mount -a` is never used
  (it would mount unrelated datasets). Child mount failures are reported in
  the response's `warnings` array, which is unchanged in shape.
- A full send replaces the destination dataset's contents, so the destination is
  a replica target: it is refused if the destination has a snapshot that does
  not carry this pair's `naslos-rep-…` prefix, or any child dataset. `-F` is
  never implicit: the API only sends it after that gate and the agent also
  requires a matching `confirm` and re-checks for foreign snapshots/children.
  Incremental receives never use `-F`, so a user snapshot on the destination is
  never deleted.
- `pruneKeep` retains the newest N destination snapshots carrying this pair's
  prefix; only those names are eligible for deletion. Source snapshots created
  by replication are not pruned here.
- Remote replication, rsync and cloud sync are `[OPEN]` (see the spec's
  `FR-REP` group); local encrypted replication is implemented (FR-ENC-07).

Plumbing added for this path: `zfs send` accepts `recursive=true` (`-r`) and
`/api/v1/zfs/snapshots/{dataset}` accepts `recursive=false`; every dataset and
snapshot name still goes through the existing validators before a command line.

### Creating a dataset (UI)

`Pools → <pool>` lists the pool's datasets and creates new ones. The API layer
(`POST /api/datasets`, `DELETE /api/datasets?name=…`) validates before anything
reaches ZFS:

| Rule | Why |
| --- | --- |
| Each name component is ZFS-safe, no traversal, no `@` | A name is interpolated into `zfs create`; `../` or a snapshot marker must not get through |
| Nested names allowed (`photos/2026`), created with `-p` | One call, and the intermediate levels are what the operator meant |
| Options limited to `compression`, `quota`, `recordsize`, `atime`, `copies`, `readonly` with validated values | `zfs create -o` accepts arbitrary properties; `mountpoint=/` would put the dataset somewhere unexpected |
| Encryption is create-time only | `encryption` + `keyformat=raw` creates an encrypted dataset whose 32-byte key lives in a Secret in `naslos-keys`; `keyformat=passphrase` creates a passphrase-keyed dataset with no stored key (the operator re-enters the passphrase after every boot). In both cases an administrator must unlock it after boot. Encrypted send/receive of a raw-key dataset is raw-only and implemented (FR-ENC-07); a passphrase-keyed source has no key Secret to copy and is refused. In-place conversion is never done (FR-ENC-01 requires a new encrypted dataset plus send/receive); the migration tooling is `[OPEN]`, see [dataset-encryption.md](dataset-encryption.md) |
| The pool must exist | Otherwise the failure surfaces after the name was accepted |
| Every destroy needs `confirm=<full dataset name>`; a non-empty dataset also needs `recursive=true`; a pool's root dataset is never destroyable through the dataset API | A dataset picker must not delete data with one unconfirmed click |
| A zvol is refused (409) and only deletes through `/api/zvols`; a VM dataset (`<pool>/vms/…`), an app-attached registered dataset, or a replication source/destination is refused (409) naming the owner | Destroying a backing dataset must not silently break a VM, app, or running replica |
| The share guard matches component boundaries in both directions (dataset inside a share path or a share path inside the dataset) and fails closed when the share store is not loaded | A parent dataset destroy must not remove a child that a share serves, and a corrupt share store must not be read as "no shares" |
| The destroy is bound to the dataset GUID the API listed and the path is re-validated immediately before the call; a busy dataset returns 409 naming the consumer | A name that was destroyed and recreated in between must not be destroyed by mistake, and a failed destroy must leave the mountpoint/canmount intact |
| The API serializes its own dataset create/destroy/snapshot/rollback/clone/promote/property routes with a per-name lock. In the agent, **ancestor-chain locks (root → leaf)** cover dataset destroy, snapshot create (including a recursive run and its schedule property), snapshot destroy, rollback, clone target, promote, dataset property writes and snapshot-schedule writes. **Per-name locks** remain for dataset create, receive, encryption key change (`change_key`; `unlock_dataset` takes no agent lock), quota writes, and zvol create/destroy/resize | A recursive snapshot on a parent and a rollback on a child must not interleave, while unrelated pool operations stay concurrent |
| A pool create accepts no `encryption`/`keyformat`/`keylocation` (create-only properties); a follow-up property failure returns a structured partial report with repair commands | A pool must not be left half-configured with no way to see it |

The UI's dataset form only asks for what matters (name, compression, quota) and
the pool page shows used/free per dataset.

### Block volumes (zvol)

A zvol is a ZFS block device (`/dev/zvol/<pool>/<name>`), not a mounted
filesystem. The API exposes it without changing the dataset surface:

| Route | Operation |
| --- | --- |
| `GET /api/zvols?pool=<pool>` | List zvols (omit `pool` for every pool) |
| `POST /api/zvols` | Create `{pool, name, size, options}` → `zfs create -p -V <size>` |
| `PUT /api/zvols?name=<pool>/<zvol>` | Resize `{size}` → `zfs set volsize=<size>` |
| `DELETE /api/zvols?name=<pool>/<zvol>&confirm=<pool>/<zvol>` | Destroy the zvol |

Rules the API and the agent both enforce (FR-ZVOL):

| Rule | Why |
| --- | --- |
| Name is validated exactly like a new dataset (strict per-component charset, no traversal, no `@`) | The name becomes an argv element of `zfs create`/`zfs destroy` |
| `size` is a validated ZFS size (`10G`, `512M`, `1.5T`); resize is growth-only | Shrinking a zvol can corrupt the filesystem inside it |
| Only `volblocksize` (512–16M, power of two) and `compression` are accepted | No arbitrary `zfs create -o` properties |
| Dataset-only options (`quota`, `recordsize`, `atime`, `copies`, `readonly`, `mountpoint`) are refused on the zvol path, and zvol-only options on the dataset path | A request cannot hop between the two APIs |
| Delete needs `confirm` equal to the full name and first checks `type=volume` | A same-named dataset must never be destroyed by mistake |
| Delete/resize is refused while the zvol is mounted, held by a sysfs holder, or open by a visible host/agent process; a ZFS `volume is busy` is mapped to the same refusal | A consumer has no chance to rescan or flush |
| A busy destroy is never retried with a forced unmount (unlike the dataset stale-mount ladder) | A busy zvol has a live consumer; taking it away is data loss |

The UI lives on the pool page (`Pools → <pool> → Block volumes (zvols)`): it
lists the pool's zvols, creates one with a name, a size and the
`volblocksize`/`compression` surface, grows one, and destroys one only after the
full `<pool>/<name>` is typed as confirmation. An iSCSI export remains `[OPEN]`
(FR-ZVOL-04); the iSCSI spike, including the in-use consumer-registration
requirement, is in [iscsi.md](iscsi.md).

### Growing a pool (adding disks)

`POST /api/volumes/zfs/{pool}/devices` → `zpool add [-f] <pool> [<topology>]
<disk>…`, surfaced as **Add Drive** on the pool page. Three properties drive the
design:

- **`zpool add` does not rebalance.** Existing data stays on the existing vdevs,
  so this adds capacity, not throughput for data already written.
- **Losing any vdev loses the pool.** A stripe vdev therefore *lowers* the pool's
  fault tolerance, which the dialog says in plain words before the button.
- **It writes to the disks.** Hence: only disks the node reports as usable whole
  disks are accepted (the system disk cannot be selected), a disk that already
  belongs to a pool is refused *even with `force`*, and `force` itself is a
  separate opt-in checkbox with its own warning.

Both the API and the agent check these, so the guardrails hold even when the UI
is bypassed.

### Widening, spares, a special vdev and a SLOG

Four further topology changes are on the pool page (details and the operator
procedure are in [operations.md](operations.md#changing-a-pools-vdev-layout)):

| Action | Command | Route |
| --- | --- | --- |
| Expand a RAIDZ vdev by one disk | `zpool attach <pool> <raidzN-M> <disk>` | `POST /api/volumes/zfs/{pool}/raidz/expand` |
| Add / remove a hot spare | `zpool add <pool> spare <disk>` / `zpool remove <pool> <disk>` | `POST` / `DELETE /api/volumes/zfs/{pool}/spares` |
| Add a mirrored special vdev | `zpool add <pool> special mirror <d1> <d2>` | `POST /api/volumes/zfs/{pool}/special` |
| Add / remove a separate log (SLOG) vdev | `zpool add <pool> log <disk>` / `zpool remove <pool> <log>` | `POST` / `DELETE /api/volumes/zfs/{pool}/log` |

RAIDZ expansion is permanent (`zpool detach` is refused for an expanded RAIDZ
vdev) and reflows data in the background; `zpool status`'s `expand:` block is
parsed into `PoolHealth.expand` and shown on the pool page.

The `siderolabs/zfs` extension ships the `zed` binary but no service starts it
(only `ext-zfs-service`, which imports pools, runs), so nothing consumes ZED
events. The API health watcher substitutes for ZED: when a pool opts in it
consumes an `AVAIL` spare for a `FAULTED` (or `UNAVAIL`/`REMOVED`) leaf with
`zpool replace`, through the agent. Opt-in is the pool-root user property
`naslos:spare-autoreplace=on|off`, which travels with the pool; a pool created
by this release is set `on`, and a pool that predates it has no property and
reads as `off` until an admin turns it on. The watcher acts only when all of
these hold: the fault was seen in two consecutive checks, no scrub or resilver
is running, and that vdev has no prior activation latch (a persisted, versioned
JSON file beside the alert-policy state). One `AVAIL` spare is picked
deterministically (lowest vdev path); a successful or failed attempt sends one
alert and writes one audit entry, and a failure is not retried on later ticks.
`GET`/`PUT /api/volumes/zfs/{pool}/spare-autoreplace` reads and sets the flag
and the pool page has a toggle; without an opted-in spare a failed disk is
replaced by hand with `zpool replace`.

A special vdev must be a two-disk mirror and, on a RAIDZ pool, can never be
removed — losing it loses the pool.
A separate log (SLOG/ZIL) vdev absorbs synchronous writes: a pool has at most one
`logs` group, only a plain (unmirrored) log disk can be removed from the page,
and losing the SLOG costs write performance only, never data, because ZFS falls
back to the main vdevs (FR-STO-15). A mirrored log is replaced with
`zpool replace`, not removed.

### AGENT-side dataset/device endpoints

- `GET/POST /api/v1/datasets/{pool}`, `DELETE /api/v1/datasets/{pool}/{name…}?recursive=true`
- `GET/POST/PUT/DELETE /api/v1/zvols` (list `?pool=`, create, resize, destroy; FR-ZVOL)
- `GET/POST /api/v1/pools/{pool}/devices` (list disks that are free / attach a vdev)
- `POST /api/v1/pools/{pool}/raidz/expand`, `POST|DELETE /api/v1/pools/{pool}/spares`,
  `GET|PUT /api/v1/pools/{pool}/spare-autoreplace`,
  `POST /api/v1/pools/{pool}/special`, `POST|DELETE /api/v1/pools/{pool}/log`
  (FR-STO-12/13/14/15)

## Storage classes & app data

`charts/naslos/values.yaml`:

```yaml
storage:
  localPath:
    enabled: true
    path: /var/mnt/local-path-provisioner
```

- **local-path-provisioner** is the only provisioner deployed; every PVC
  (OpenLDAP, shares, buddy) binds through it.
- **ZFS LocalPV is not installed.** A `storage.zfsLocalPV` block used to sit here
  but no template consumed it, the provisioner was never deployed and its pool
  name did not exist on the node; the block was removed on 2026-09-19
  (AUDIT-M13). Install the provisioner and add a `naslos-zfs` StorageClass first
  if ZFS-backed PVCs are wanted.

## Lifecycle & gotchas

See [architecture.md](architecture.md) → "ZFS Pool Lifecycle" and
"Talos-Specific ZFS Gotchas" for boot import, shutdown export, SELinux,
mount-under-`/var`, and noexec notes.

## Configuration env

| Variable | Default | Meaning |
| --- | --- | --- |
| agent `NODE_NAME` | from `spec.nodeName` | Which node this agent runs on |
| `LDAP_*` | see api.md | LDAP connection (for OpenLDAP's ZFS-backed PVCs) |

## Guided storage planner (`FR-SETUP`)

`POST /api/setup/plan` (admin-only, read-only) turns the node's inventory into
storage options; `POST /api/setup/apply` (admin-only, audited, background job)
applies one of them through the same pool create/import paths and guards as
the rest of the API. The Easy-mode wizard UI is a separate package (E3); the
API is usable directly and its TypeScript types live in `ui/src/lib/setup.ts`.

### Grouping and plans

- Active pools are read through the agent's strict listing
  (`GET /api/v1/pools?strict=true`): any failed `zpool status`/member read
  fails the plan/apply (`502` with the sanitized strict-listing reason), and
  each active pool's `topology` is populated from its `zpool status -L` config
  tree (`mirror`, `raidz1`/`2`/`3`, `single`). Topology is fail-closed for
  mixed or unrecognised top-level vdev classes (empty string, which setup
  refuses). Groups are classified structurally: a non-leaf row with children
  is an auxiliary group (`logs`/`special`/`cache`/`spares`/`dedup`), while a
  leaf named `logs` is a single-disk data vdev. Member resolution is one
  ordered algorithm: probe first — an absolute `/dev/...` name is canonicalised
  directly, and every other non-empty slash-free name other than `.` or `..`
  (including all-digit, `zd0`-shaped, kernel-shaped names such as `nvme-eui…`,
  and group/synthetic-looking names, as well as single components containing
  `..` such as `data..backup`) is probed against every
  `/dev/disk/<scheme>/<name>` directory, `/dev/mapper` and `/dev` (names
  containing `/`, or equal to `.` or `..`, are never joined onto scheme
  directories). Each
  candidate is canonicalised under the host `/dev` and kept only when it lands
  on a strict kernel node (`sd`/`vd`/`hd`/`xvd` plus digits,
  `nvmeNnN[pN]`, `mmcblkN[pN]`, `dm-N`). Distinct canonical devices are
  compared literally: more than one fails closed as an ambiguous alias (a
  partition alias and a whole-disk alias for the same disk are deliberately
  ambiguous, not normalized), and exactly one is returned. If nothing
  resolved, a slash-free strict kernel name (or `/dev/<kernel>`) falls back to
  `/dev/<name>`. Only after all of that, an unresolved leaf is skipped when it
  is a bare (slash-free) numeric GUID, a zvol (`zdN`, `/dev/zdN`,
  `/dev/zvol/...`), a relative dataset row (contains `/`, is not absolute, has
  no `..` component), a vdev-group name, or a synthetic vdev label (dRAID
  distributed spares and `indirect-`/`removing-`/`replacing-`/`spare-N`).
  Everything else — including empty names, `.`/`..` traversal names and
  absolute non-`/dev` paths (including unresolved `/dev/<digits>`) — fails
  closed. A pool with an empty/missing member list or unknown topology is
  refused — setup never binds a pool with zero disks or destroys it without
  its member serials/sizes; the agent's strict listing itself rejects a pool
  with an empty/missing member list, and setup separately refuses an active
  pool whose topology is unknown.
- Importable pools are parsed from the real `zpool import` config tree (no
  header row; one-token cache/spare members; numeric GUIDs for missing devices
  dropped) with the same depth/topology rules, alias resolution and
  auxiliary-group exclusion, so importable `disks` and `topology` are
  populated for real OpenZFS output and multi-pool imports compare the
  imported pool's active topology against the token meaningfully.
- Only real whole disks are considered. System disks, virtual/CD-ROM devices,
  disks with an unknown media kind or zero size, disks in an active pool
  (unless `startFresh` is planned), disks belonging to an importable (exported)
  pool, and disks holding a `zfs_member` label are left out (a start-fresh
  plan admits active-pool disks even when their old label is still visible).
  Each unassigned disk appears in `unassigned` (and in `disks[].reason`) with a
  human reason.
- Eligible disks are grouped by media **kind** — `HDD` vs `SSD` (SSD and NVMe
  are one kind) — and never mixed in a group, vdev or plan. Within a kind,
  disks are grouped by **similar size**: the larger disk must be within 10% of
  the smallest in the group; anything further from the group starts its own
  group (and usually its own pool).
- Each plan proposes one pool per group (first group gets the requested
  `poolName`, later groups `-2`, `-3`, …; existing/importable names are
  reserved and skipped). Useable capacity is the raw theoretical capacity
  before ZFS overhead, based on the smallest disk in the group `S`:

| Strategy | 1 disk | 2 disks | 3 disks | 4–5 disks | 6+ disks |
| --- | --- | --- | --- | --- | --- |
| `most-space` | single (`S`, 0 failures) | stripe (`single`, `2S`, 0) | stripe (`3S`, 0) | stripe (`NS`, 0) | stripe (`NS`, 0) |
| `balanced` | single (`S`, 0) | mirror (`S`, 1) | RAIDZ1 (`2S`, 1) | RAIDZ1 (`(N-1)S`, 1) | RAIDZ2 (`(N-2)S`, 2) |
| `most-protection` | single (`S`, 0) | mirror (`S`, 1) | 3-way mirror (`S`, 2) | RAIDZ3 (`S`, 3) | RAIDZ3 (`(N-3)S`, 3) |

`toleratedFailures` is the number of disk failures the pool survives. The plan
also carries `usableBytes` (sum of its pools) and warnings. Warnings cover
unsafe layouts: `single_disk` (a one-disk pool has no redundancy),
`no_redundancy` (a stripe of two or more disks loses data on any disk failure),
`uneven_sizes` (disks within the 10% tolerance still reduce usable capacity to
the smallest), `erase_required` (a plan disk carries data signatures, or is a
start-fresh plan member of an existing pool, and needs explicit erase consent),
`mixed_kinds` (HDD and SSD groups are planned separately), and
`no_free_disks` when nothing is eligible.

### Importable pools

`importablePools` lists the agent's exported pools with name, state, topology,
disks, matching discovered `diskDetails` (device, serial, size) and `contents`:
managed-dataset registry labels whose `hostPath` is inside
`/var/mnt/<pool>` (plus each VM's `<pool>/vms/<name>` dataset), shares whose
path is inside the pool, apps attached to those registry datasets and VMs
whose `pool` field matches; records for any other pool are excluded. ZFS
cannot enumerate datasets inside an exported pool without importing it, so
pre-import contents come from the API's records (after a config import or on a
configured node).

### Consent token and apply

Every plan and importable pool carries a `consentToken`: an HMAC-SHA256 over a
canonical JSON payload of the exact plan and disks (action, strategy, base pool
name, pool names/topologies/usable bytes/tolerated failures, each disk's
device/serial/size, the sorted bound existing-pool set with topology and
member disks, the start-fresh flag, and `issuedAt`) keyed with 32 random bytes
generated per API process. The key never leaves the server and is never
logged; tokens expire 15 minutes after `issuedAt` and a restart invalidates
outstanding tokens (re-run the planner). `POST /api/setup/apply` re-derives the
current plan from live discovery and compares it with the token payload:

| Condition | Response |
| --- | --- |
| Missing/forged/tampered token, malformed body, unknown plan, wrong `confirm` | `400` |
| Strategy/pool name/`startFresh` changed, disk removed/added, disk serial or size changed (`preflight` rechecks in the job too) | `409` |
| A plan disk has data signatures and `eraseConsent` does not name its **serial** (device paths are not accepted) | `409` |
| A pool already exists and this is not an import without a start-fresh plan | `409` |
| The bound existing-pool set changed (a pool appeared, vanished or changed membership) | `409` / failed preflight |
| Token `issuedAt` is older than 15 minutes, or missing/malformed | `400` |
| A setup apply job is already running | `409` |

`eraseConsent` is a list of disk serials; any disk in the plan with signatures
(Talos `discoveredvolumes`), including a filesystem such as `ext4`, requires its
serial there before any job is queued or before the job's create step runs.

### D11, start fresh and import

D11 (defined in `docs/spec.md` §3.19 `FR-EASY`) seeds the wizard trigger from
state; the destructive storage step runs only while no active pool exists (so
an upgraded node with a pool is seeded as complete and never sees the wizard).

- A normal `create` apply is allowed only while **no active pool exists** (D11).
  `POST /api/setup/plan` with `startFresh:false` excludes active-pool disks and
  reports `canCreate:false` / `existingPoolsPresent:true`.
- `startFresh:true` is a separate plan bound into the token: it admits active
  pool disks and requires the literal typed confirmation `"start fresh"` with
  exact comparison (no trimming or case folding) on every start-fresh apply,
  even on a node with no pool; the job stores and re-checks it in preflight
  before touching anything. The job's `destroy-existing` step destroys only
  the existing pools bound into the token (names, topology and member disks),
  through the agent's existing destroy path (`force=true`), re-running preflight
  immediately before each destroy. A pool that appeared, disappeared or changed
  membership since planning aborts (`409` at apply, or a failed preflight after
  the 202 response). Because a destroyed pool's disks can still report a ZFS
  signature until `wipefs` runs, the create guard allows that label only for
  the intersection of the destroyed pools' member disks and the consented
  `wipefs` devices (still requiring the serial in `eraseConsent`); a consented
  free disk that gains a `zfs_member` label is explicitly not covered and is
  refused. A start-fresh plan also requires the serial in `eraseConsent` for
  every plan disk that belongs to an existing pool, even when no signature was
  discovered. Existing pools are never touched without this explicit plan +
  confirmation.
- `action:"import"` is allowed while pools exist and imports the selected
  importable pools through the existing import path (never forced, confirm
  empty); it never modifies an existing active pool, and a pool that is already
  active is refused `409` rather than re-imported.

### Background job and drive check

A multi-group create plan creates one pool per group in sequence; the preflight
before each later create verifies the already-created pools (topology and
member disks), and the erase-consent recheck covers only pools not yet created
by this job so clean disks do not need a synthetic consent after the first
pool writes its ZFS label. Multi-pool imports verify each already-imported pool
against its token before importing the next.

`POST /api/setup/apply` validates synchronously and returns `202 {jobId, job}`;
only one setup job runs at a time and the history keeps the running job plus
the newest 20 finished jobs (pruned again when a job finishes). Base steps are
`preflight`, optional `drive-check` + `revalidate`, and the destructive
`destroy-existing` / `create-pool:<name>` / `import-pool:<name>` steps are
derived from the preflight snapshot. Steps report
`pending|running|succeeded|failed|skipped` with messages, timestamps and
`progress: {completed, total}` via `GET /api/setup/jobs` and
`GET /api/setup/jobs/{id}`. The job reuses `create_pool_with_guards` and
`import_pool_with_guards` (the same functions the regular routes call),
re-running preflight immediately before every step and revalidating bound disk
device/serial/size inside those helpers right before the agent call; it adds
no new `zpool`/`zfs` code.

With `checkDrives:true`, a `drive-check` step snapshots each disk's existing
self-test log, starts a SMART **short** test through the shared self-test start
path (node-settings standby/scrub guards, pending marker in the self-test
store), and polls the log before any create/import. `in_progress` always keeps
waiting, pre-existing same-hour entries are identified by the pre-start
snapshot and ignored, and the scheduler's `START_GRACE` applies when no
in-progress poll was observed. After the drive check the job re-runs its full
plan/import preflight (`revalidate`) before any destructive or import step. A
failed or timed-out test fails the job before any destructive step; a disk
skipped because it is in standby is recorded as `skipped` and does not block
the apply. The timeout and poll interval default to 600 s and 5 s
(`SETUP_DRIVE_CHECK_TIMEOUT_SECONDS`, `SETUP_DRIVE_CHECK_POLL_SECONDS`).

### Destructive-operation guards



Creating or extending a pool erases the selected disks, so three independent
checks stand between a request and `wipefs --all`:

1. **API: disk ownership and signatures.** The disk list comes from Talos
   (`get disks` / `get discoveredvolumes`), the system disk is excluded, and a
   disk that belongs to any pool is refused even with `force`. Ownership is
   read through the agent's strict listing; a failed strict read keeps the
   agent's status (`502`/`503`), and a strict pool with no parsed member disks
   fails closed. Signatures are
   attributed to their parent disk: a disk holding a **`zfs_member`** label is
   refused outright ("import or destroy that pool first"), and any other
   filesystem requires the disk to appear in the request's `wipeConfirmed`
   list. Ownership and signature lookups **fail closed**: if either cannot be
   read, the request is rejected rather than assumed safe.
2. **Agent: canonical device identity.** Request paths are canonicalized
   (`/dev//sdb`, `/dev/disk/by-id/...` and `/dev/mapper/...` all resolve to the
   real node) and must be whole disks. Pool membership is keyed by the same
   canonical name, so an alias cannot hide a member.
3. **Agent: strict membership and exported pools.** Destructive paths use
   `pools_strict()`, which fails if any `zpool status` cannot be read (a
   suspended pool is exactly that case), and refuse any disk that appears in
   `zpool import` output — the label would be destroyed before the import flow
   could recover it. A process-wide mutex serializes check → wipe → create, so
   two concurrent requests cannot both claim one disk. The agent also refuses
   any candidate (data disk or cache) whose partitions are mounted, whose
   partition backs the host root, or whose partition has a device-mapper/md
   holder: it reads the host's `/proc/mounts` and
   `/sys/class/block/<disk>/*` itself, because the API-side system-disk
   exclusion must not be the only guard before `wipefs --all`/`zpool create`.
   The same guard runs on `zpool add`.

The UI mirrors the rules: disks holding a ZFS label are not selectable, a disk
with existing data shows a signature badge, and the create button stays
disabled until the operator ticks "Erase this disk and everything on it".

## Pool destroy and import-all

`DELETE /api/volumes/zfs/{pool}` requires `confirm=<pool>`. `zpool destroy` runs
**without** `-f` unless the request also sends `force=true`, so a pool whose
datasets are mounted or busy fails instead of being torn down. The agent's
`DELETE /api/v1/pools/{pool}` applies the same rule; there is no unconfirmed
destroy path.

`POST /api/volumes/zfs/import` requires either a pool name or an explicit
`{"all": true}`. A malformed or empty body is rejected, because the previous
fallback imported every importable pool with `-f`.

Concurrent `zfs send`/`receive` streams are capped (`agent.maxStreams`,
`AGENT_MAX_STREAMS`, default 8) and a restore fails after
`agent.streamIdleTimeoutSecs` (default 300 s) without body data. A local
replication job holds two slots (its send and its receive), and a Buddy transfer
uses the same pool, so size the cap for the number of concurrent transfers plus
headroom.

### Receive limits and failure cleanup

- A single receive body is capped at **1 TiB** (`MAX_STREAM_BODY_BYTES`,
  `1 << 40`). The cap is a stream-size limit, not a dataset quota: a larger
  legitimate restore must be split (for example a full send followed by
  incrementals) or performed with the ZFS CLI on the node. The agent returns
  `400` and stops reading; the API surfaces that as a failed job.
- A mid-stream failure (stalled body, read error, body over the cap, a
  broken pipe, or a non-zero `zfs receive` exit) aborts the receive with
  `zfs receive -A <dataset>` before the error response. That clears the
  resume token, destroys any `%recv` snapshot and rolls a partial
  incremental back to its pre-receive state (a partial full receive's
  dataset is destroyed). The cleanup is best effort and logged; the
  original error is what the caller sees.
- Receive cleanup runs under the same per-dataset mutation lock as the
  receive itself, so a concurrent create/destroy/rollback cannot interleave
  with it.
