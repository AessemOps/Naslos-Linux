# Easy mode and Folders

Easy mode is a per-user presentation of the same API and RBAC: a short
household navigation (Home, Folders, Apps, Remote access, Backup, Users,
Settings), a guided first-run setup, and composed pages for routine tasks. The
Easy/Advanced toggle is stored server-side per uid (`FR-EASY-03`), and Easy
mode only hides and composes UI — it never widens the API or RBAC (D10).

## Folders

The **Folders** page (`/folders`, linked from the Easy navigation) is the
household entry point for storage. A **folder** is one composed object:

- a ZFS dataset `<pool>/<name>`;
- an enabled, browseable SMB share rooted at that dataset's mountpoint
  (`/var/mnt/<pool>/<name>` by default), optionally flagged for Time Machine;
- a permission preset from the existing ACL editor allow-list; and
- an optional daily snapshot schedule ("Keep versions", `02:00` UTC, newest 7
  kept by default).

The underlying operations are the existing dataset, share, ACL and
storage-schedule APIs plus the agent's dataset-root ownership step
(`POST /api/v1/shares/dataset-owner`, which sets `10001:10000` mode `02770`
through the same symlink-safe helper as `set_share_owner`). Nothing about RBAC
changes: create and delete are admin-only and audited, and the list uses the
same admin read scope as shares and datasets.

### Create wizard

The wizard is seeded from the current state (the available pools) and offers
five presets:

| Preset | Dataset / share name | Permission default | Time Machine | Keep versions |
| --- | --- | --- | --- | --- |
| Documents | `Documents` | Household can read and write | off | on |
| Photos | `Photos` | Household can read and write | off | on |
| Media | `Media` | Household can read | off | off |
| Backups | `Backups` | Only me | off | on |
| Time Machine | `TimeMachine` | Household can read and write | on | off |

The wizard lets the operator edit the name, choose the permission, toggle
**Keep versions**, and toggle **Use for Time Machine** before submitting
`POST /api/folders`. The three permission labels map to the existing presets
without inventing new ones:

| Easy label | ACL preset | Meaning |
| --- | --- | --- |
| Only me | `private` | Owner full access; group and others none |
| Household can read | `group-read` | Owner full access; household (the owning standard users group) read/traverse |
| Household can read and write | `group-write` | Owner and household full access |

If the node has no pool yet, the wizard explains that storage must be created
first and links to `/pools` (the destructive storage step itself lives in the
first-run setup flow, not in the folder wizard).

### Transactional create

`POST /api/folders` holds a per-folder lock for the whole sequence. It
preflights the pool, both share stores (`shares` and `samba_users` must have
loaded), target name/path collisions and any share path overlapping the new
path in either direction (ancestor, descendant or equal via `paths_overlap`)
before creating anything. It then runs:

1. create the dataset, capture its GUID and verify its mountpoint equals the
   expected path; the dataset lock is held across create, capture, mountpoint
   verification, ownership provisioning and share creation, and a folder named
   `vms` (the VM-reserved `<pool>/vms`) is refused before any mutation;
2. give the fresh dataset root the share service ownership and mode
   (`10001:10000`, `02770`) through the agent, before any ACL guard reads it;
3. create and apply the SMB share and capture its full identity;
4. apply the ACL preset (inherit) through the existing permission handler and
   its service-account guards;
5. create the snapshot schedule when Keep versions is on.

If a step fails, everything this request created is rolled back in reverse
order: delete the schedule (if its id cannot be determined, the schedule
created for that target is deleted and reported), delete the share only if it
is still the exact share this request created (APPLY_LOCK compare-and-delete),
and destroy the dataset non-recursively only if its current GUID still equals
the captured GUID (the ACL lives on the new dataset root and is removed with
it). If the share rollback fails (for example someone replaced or repointed the
share), dataset rollback is aborted and both resources are reported. Only
resources created in this request are touched; pre-existing datasets, shares,
ACLs and schedules stay exactly as they were. A successful create returns the
folder built from the created objects, never `null`.

A failed rollback is reported explicitly: the response's `error` names what
was left behind, `leftBehind` lists `{kind, name, error}` entries, and the API
writes a `folders.rollback.failed` audit record with the failed step, cause,
what was rolled back, and what remains. The wizard stays open and displays that
error so the operator knows exactly which resources need manual cleanup.

### List and advanced datasets

`GET /api/folders` returns:

- `folders`: datasets whose mountpoint is served by an **enabled, browseable
  SMB** share rooted exactly at that mountpoint (one folder per dataset, named
  after the matching share in plain name order), with the share details, pool,
  path, usage, Time Machine flag, Keep-versions state and snapshot schedule.
  Disabled schedules do not count as Keep versions; an enabled match wins;
- `advanced`: every other dataset, including datasets with only subfolder
  shares, NFS/disabled/non-browseable shares, or only ancestor/descendant
  shares. The page shows these read-only as **Other datasets (advanced)** and
  links to the existing Datasets page.

The card renders the protocol from `folder.share.protocol`. The wizard keeps a
failed pool load retryable with a **Retry** control, shows client-side name
errors on the name field (with `aria-describedby` and `aria-invalid` on the
name and pool controls), and shows API errors only in the top alert.

The Advanced-mode Datasets and Shares pages are unchanged and remain the place
for custom datasets, NFS shares, subfolder shares, quotas and lifecycle work.

### Delete

Deleting a folder requires typing the exact folder name into the confirmation
dialog. `DELETE /api/folders/{name}?confirm=<name>` refuses a missing or
mismatched confirmation before touching anything, refuses a share that is not
an enabled, browseable SMB share at a dataset root, and reuses the existing
share-delete and dataset-destroy guards under the same per-folder lock as
create:

- the dataset destroy guard runs with the folder's own share excluded: VM
  datasets, datasets attached to an app, other shares overlapping the path,
  running replication/cloud jobs, and pool roots/zvols block the delete in
  preflight before any mutation;
- the dataset GUID is captured and the destroy is bound to it, so a
  replacement dataset under the same name is never destroyed;
- the share is removed with an APPLY_LOCK compare-and-delete helper (a
  replaced/repointed share is refused and reported); a failed
  `restore(previous)` in the share handlers is surfaced, never ignored;
- every exact-target snapshot schedule is removed regardless of `enabled` (so
  a disabled schedule cannot be left dangling), only successful removals are
  tracked, not-found is already removed, a failed removal is reported (the
  store's remove saves before committing memory), and removed schedules are
  restored with `put_checked` if a later step fails, reporting any refused
  restore;
- held snapshots and agent-side refusals surface as errors;
- child datasets plus Keep-versions snapshots inside the folder are destroyed
  recursively with it.

If share deletion fails, the schedules removed before it are restored with
`put_checked` and any refusal is reported in `leftBehind`. If dataset
destruction fails, the datasets are re-listed and the share and removed
schedules are restored only when the dataset still has the captured GUID and
mountpoint; after a replacement or disappearance (or an unverifiable re-list)
they are not restored and are reported in `notRestored` (and the audit). An
incomplete restore is reported in `leftBehind` and audited. Share deletion uses
a typed compare-and-delete outcome (Missing, Replaced,
ApplyFailedRecordRestored, ApplyFailedRecordMissing, StoreCorrupt,
StoreWriteFailed) and a Missing share is not reported as left behind;
config-import share writes take the same apply lock. Concurrent deletes of the same folder are serialized and never
resurrect a removed schedule. A successful delete removes the dataset
(including its Keep-versions snapshots and child datasets), the share, and the
folder's schedule.

### API

| Method | Path | Description |
| --- | --- | --- |
| GET | `/api/folders` | `{folders, advanced}` classification |
| POST | `/api/folders` | Compose dataset + share + ACL preset + optional schedule transactionally |
| DELETE | `/api/folders/{name}?confirm=<folder name>` | Typed-confirmation delete with share/dataset guards |

Admin-only, audited (`folders.create`, `folders.delete`,
`folders.rollback.failed`). Full request/response shapes are in
[api.md](api.md#folders-easy-mode-see-easy-modemd).

### Verification

- Rust integration tests: `rust/api/tests/folders.rs` (fresh root ownership
  provisioning, transactional rollback at every step boundary with
  pre-existing resources untouched, GUID/share swap races, failed-rollback
  reporting and audit, list classification including NFS/disabled/
  non-browseable/ancestor/descendant/multiple shares and disabled schedules,
  typed-confirmation delete, recursive child destroy, concurrent double delete,
  admin-only RBAC) plus the `folders::tests` schedule cleanup/restore unit tests.
- Mocked Playwright: `ui/tests/folders.spec.ts` (Easy navigation, list, wizard
  presets/permissions/Keep versions, pool retry, protocol rendering, API-error
  placement, rollback error display, typed-confirmation delete, axe-clean in
  dark and light themes, preview-reachability skip guard). Run it with
  `npm run test:mocked` or `./node_modules/.bin/playwright test
  tests/folders.spec.ts --project=mocked` against `vite preview`.
