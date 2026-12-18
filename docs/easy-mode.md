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
storage-schedule APIs. Nothing about RBAC changes: create and delete are
admin-only and audited, and the list uses the same admin read scope as shares
and datasets.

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

`POST /api/folders` preflights the pool, target name/path collisions and the
share store before creating anything. It then runs:

1. create the dataset;
2. create and apply the SMB share;
3. apply the ACL preset (inherit) through the existing permission handler and
   its service-account guards;
4. create the snapshot schedule when Keep versions is on.

If a step fails, everything this request created is rolled back in reverse
order (schedule → share → dataset; the ACL lives on the new dataset root and is
removed with it). Only resources created in this request are touched;
pre-existing datasets, shares, ACLs and schedules stay exactly as they were.

A failed rollback is reported explicitly: the response's `error` names what
was left behind, `leftBehind` lists `{kind, name, error}` entries, and the API
writes a `folders.rollback.failed` audit record with the failed step, cause,
what was rolled back, and what remains. The wizard stays open and displays that
error so the operator knows exactly which resources need manual cleanup.

### List and advanced datasets

`GET /api/folders` returns:

- `folders`: datasets whose mountpoint is served by a share rooted at that
  mountpoint (one folder per dataset, named after its lexicographically first
  share), with the share details, pool, path, usage, Time Machine flag,
  Keep-versions state and snapshot schedule;
- `advanced`: every other dataset, including datasets with only subfolder
  shares. The page shows these read-only as **Other datasets (advanced)** and
  links to the existing Datasets page.

The Advanced-mode Datasets and Shares pages are unchanged and remain the place
for custom datasets, NFS shares, subfolder shares, quotas and lifecycle work.

### Delete

Deleting a folder requires typing the exact folder name into the confirmation
dialog. `DELETE /api/folders/{name}?confirm=<name>` refuses a missing or
mismatched confirmation before touching anything, refuses a share that is not
a dataset-root folder, and reuses the existing share-delete and dataset-destroy
guards:

- the dataset destroy guard runs with the folder's own share excluded: VM
  datasets, datasets attached to an app, other shares overlapping the path,
  running replication/cloud jobs, and pool roots/zvols block the delete;
- held snapshots and agent-side refusals surface as errors;
- the folder's own exact-target snapshot schedule is removed along with the
  share and dataset, and child datasets plus Keep-versions snapshots inside it
  are destroyed with the folder.

If share deletion or dataset destruction fails, the share and schedules removed
by the attempt are restored; an incomplete restore is reported in
`leftBehind` and audited. A successful delete removes the dataset (including
its Keep-versions snapshots and child datasets), the share, and the folder's
schedule.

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

- Rust integration tests: `rust/api/tests/folders.rs` (transactional rollback
  at every step boundary with pre-existing resources untouched, failed-rollback
  reporting and audit, list classification, typed-confirmation delete and
  reused guards, admin-only RBAC).
- Mocked Playwright: `ui/tests/folders.spec.ts` (Easy navigation, list, wizard
  presets/permissions/Keep versions, rollback error display, typed-confirmation
  delete, axe-clean in dark and light themes). Run it with
  `npm run test:mocked` or `./node_modules/.bin/playwright test
  tests/folders.spec.ts --project=mocked` against `vite preview`.
