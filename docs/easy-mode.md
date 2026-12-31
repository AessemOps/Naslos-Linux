# Easy mode

Easy mode is the household-facing view of one Naslos UI (decision D10): a
short navigation (Home, Files, Search, Folders, Apps, Remote access, Backup,
Users, Settings for administrators) and plain-language pages that compose the
existing APIs. Non-admin accounts see only Dashboard, Files, Search and Account
in both modes (FR-FILE-15). Easy mode only hides and composes UI; the API and
RBAC are unchanged. The per-user Easy/Advanced toggle lives in the sidebar
footer and is stored server-side
(see [spec.md](spec.md#319-easy-mode-and-first-run-setup-fr-easy)). The
`/files` browser (FR-FILE-15) is documented in
[`user-guide.md`](user-guide.md#files); its API client is isolated in
`ui/src/lib/files/api.ts` against the implemented contract in
[`api.md`](api.md#file-browser-and-share-links-fr-filefr-link) and the
broker routes are implemented (A1–A3/B1).

Package E1 provides the shell, setup state and toggle; package E3 owns the
**`/setup` first-run wizard** (FR-EASY-10…15); package E4 owns Folders; package
E5 owns **Easy Home and Easy Apps** (FR-EASY-20…22); packages N2/N5 add Remote
access (NetBird); E6 adds the step-by-step [user manual](user-guide.md#getting-started).
Each package documents its own sections below.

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

## Easy Home (`/` in Easy mode)

Easy mode replaces the Advanced dashboard at `/` with five health cards in a
responsive grid. Advanced mode keeps the existing dashboard unchanged. Every
card has a plain-language status, a detail line and a "what to do" link to the
page that resolves it. Each card owns its loading, error (with **Retry**) and
empty state, so one failing source never blanks the page.

| Card | Data source (existing endpoints only) | Link | States |
| --- | --- | --- | --- |
| **Storage** | `GET /api/dashboard` (`zfs.pools` health/capacity and `zfs.lockedDatasets`) | `/pools` | Loading; error + Retry; "No storage yet"; healthy; degraded/faulted pool; locked dataset; ≥ 90 % / ≥ 95 % capacity warning |
| **Last backup** | `GET /api/buddy/jobs`, `GET /api/cloud/jobs` (send jobs only), `GET /api/replication/jobs` | `/backups` | Loading; error + Retry when every source fails; "No backups yet" when empty or a source answers `503` (feature not configured); latest job across the three sources (running/succeeded/failed/cancelled) |
| **Remote access** | `GET /api/remote-access/netbird` (N2 status + N3 managed-domain/rescue fields), admin-only | `/remote-access` | Non-admins see Admin only with no request; admins see Not set up / Disconnected / Connected; when connected without a managed domain it explains that no DNS name can be published and offers the raw NetBird IP dashboard URL (certificate warning accepted; Authelia gets an exact-host cookie/rule) and Talos API endpoint `<netbird-ip>:50000` as rescue access |
| **Updates** | `GET /api/system/updates` (existing web-upgrader state) | `/system` | Loading; error + Retry; update checks off; neutral "No update check has run yet" when `checkedAt` is empty or `blocked` says no check has run; warn "Update blocked" with the API's reason for any other non-empty `blocked` (other than `no newer release`); up to date only when no newer release exists; update available (ready or blocked with the API's reason) |
| **Alerts** | `GET /api/dashboard` (unhealthy pools, locked datasets), `GET /api/system/ups/status` (on battery, low battery, shutdown), plus the admin-readable notification channel settings (`/api/notifications`, `…/webhook`, `…/smtp`, `…/syslog`) for the delivery summary | `/notifications` | Loading; error + Retry when the baseline health reads fail; "No active alerts" when nothing needs attention; "N items need attention" listing each issue; admin-only channel summary (or "No alert channel is set up yet", and a partial-check note when only some channel settings fail); baseline users see "Alert settings are admin only." and still get their health issues |

Notes:

- There is no new alerts or home endpoint: the cards compose the existing
  read-only endpoints and keep the same RBAC. `/api/dashboard` and
  `/api/system/ups/status` are baseline-readable; the backup job lists,
  `/api/system/updates` and the notification channel settings are admin-only.
  A baseline user sees an "Admin only" status on the Last backup and Updates
  cards, an explicit "Alert settings are admin only." note on the Alerts card
  (which still shows baseline health issues), and the sidebar does not request
  the admin-only app/system update summaries for a baseline user.
- A `503` from a backup source means that feature is not configured on this
  node ("whichever exist") and is treated like an empty job list, not as a
  failure.
- The latest backup is chosen by `finishedAt`/`startedAt`; cloud restore and
  verify jobs are not backups and are ignored.
- A source whose health read fails while another succeeds still renders; the
  card notes that some checks could not run. The full error state with Retry
  is reserved for a card whose reads all fail.

## Easy Apps (`/apps` in Easy mode)

Advanced mode keeps the existing **Installed / Catalog / Sources** tabs
unchanged. Easy mode replaces the page with a curated catalog grid:

- **Curated grid.** `GET /api/catalog` supplies installed-catalog entries. A
  curated list of household app slugs (media, photos, files, home automation,
  passwords, documents, search, indexers) leads the grid; any other catalog
  entry follows alphabetically so nothing becomes unreachable. Each card shows
  the app icon, name, description, category and version, and an **Install**
  button.
- **One-step install dialog.** Opening an app loads `GET /api/catalog/{name}`
  (manifest `defaultValues`, schema properties, exposure defaults, services,
  privileged flag), `/api/datasets`, `/api/shares`, `/api/datasets/registry`
  and `/api/domains`. The dialog installs with one click using the catalog's
  recommended values (`POST /api/apps` with `confirmed: true`, `values`,
  `baseDomain`, `datasets`, `env: []`). `values` starts from the manifest's
  `defaultValues`; when at least one folder is selected and the app exposes
  `puid`/`pgid` schema fields still at their schema defaults, the dialog
  applies the same dataset-owner override as the Advanced wizard
  (`puid: 10001`, `pgid: 10000`). A catalog entry marked `privileged: true`
  requires the same explicit privileged confirmation as the Advanced wizard.
  Install failures are shown inline in the dialog; a successful enqueue is
  tracked by the existing app-jobs drawer. Loading, error (with Retry) and
  empty states exist for the catalog, the app detail (an empty detail body or
  a `404` shows "This app is no longer available in the catalog" without
  Retry), folders and domains (the empty domain state is the "No base domain is
  configured" note).
- **Folder picker instead of the dataset picker.** The Easy dialog lists
  folders derived UI-side from `/api/datasets`, `/api/shares` and
  `/api/datasets/registry` (the E4 FR-EASY-06 folder rule without depending on
  `/api/folders`): a folder is a dataset with an **enabled, browseable SMB
  share whose cleaned path equals the dataset's cleaned mountpoint**. A
  non-SMB, disabled or non-browseable share does not count, and a share rooted
  in a subfolder does not classify its dataset as a folder; when several
  shares match one dataset the share with the code-point-smallest name (Rust
  `str::cmp` Unicode code-point order, not locale collation or UTF-16 code
  units) names it. Each folder is matched to its dataset-registry record by
  normalised `hostPath === mountpoint`, and the selection sent as `datasets`
  is the **registry record `name`** (`POST /api/apps` rejects raw ZFS dataset
  names). Folders without a registry record are shown disabled with
  **Not registered for apps — register it in Advanced → Datasets** (with a
  link to `/datasets`); locked encrypted datasets (`keystatus: unavailable`)
  and locked shares are disabled with **Locked — unlock this dataset first**;
  a private registry dataset attached to another app is disabled ("Attached to
  … — detach it or register it as shared"), and a shared selected folder shows
  the shared-data warning. Multiple selection is allowed and the empty state
  links to `/shares` (Folders).
- **Exposure in plain words (D9).** The dialog asks "Who can use this app?"
  with three radio choices and maps them onto the current exposure API
  without changing it:

| Plain label | D9 level | Current flags sent to `POST /api/apps` |
| --- | --- | --- |
| **Only at home** | Local | `localOnly: true` (the Easy default until Remote access is connected) |
| **Home + my devices** | Private | `localOnly: false` and `level: "private"` — enabled once the API reports the `levels` capability (FR-NB-13; the N4 API does); otherwise **disabled** with the visible hint **Needs Remote access** |
| **Anyone on the Internet** | Public | `localOnly: false` |

  The mapping lives in `ui/src/lib/easy/exposure.ts`. `privateExposureSupported`
  is the single place that turns the Private level on once the catalog/apps
  exposure payload reports the D9 `level` (or a `levels` capability list; the
  N4 API reports `levels: ["local","private","public"]`). Local/Public still
  omit `level` in the Easy mapping (the server derives the legacy flag). On the
  N4 server a Private app publishes only an A record to the NetBird IP and a
  LAN+NetBird allowlisted route, never a public CNAME (FR-NB-14/15). TLS,
  Authelia auth, subdomain and the app's own Internet egress default come from
  the catalog entry as before; an app with neither TLS nor auth is kept
  local-only as a fail-safe. The Public description is conditional on the
  catalog's `auth`: when `auth: false` it says Authelia sign-in is off instead
  of promising it applies. Choosing Public for an entry with only one of
  `auth`/`tls` off shows the Advanced wizard's unsafe-exposure warning and
  requires its explicit confirmation checkbox before Install is enabled. When
  **both `auth` and `tls` are false**, the app is locked to Local: both Public
  and Private are disabled with the hint "TLS and login are both off — this
  app stays on your home network", any non-local level is reset, and the
  fail-safe sends `localOnly: true` with no `level` field, so the dialog and
  the local-only payload cannot disagree. Authelia rules are unchanged at
  every level.

## Remote access (`/remote-access` in Easy and Advanced)

The **Remote access** page (`ui/src/routes/remote-access/+page.svelte`) is the
single household and admin surface for NetBird, linked from both the Easy and
Advanced sidebar and from the Easy Home card (`RemoteAccessCard` links to
`/remote-access`). It is admin-only: a non-admin sees an **Admin only**
message, every action is disabled and no NetBird API request is made.

The page and setup wizard step 7 share `ui/src/lib/components/RemoteAccessFlow.svelte`
and the `$lib/easy/remoteAccess.ts` seam:

- **Guided flow:** create a free NetBird account (`https://app.netbird.io` /
  `https://netbird.io`); create a one-off or limited-use setup key
  auto-assigned to the `naslos` group with the recommended policy (never use
  the built-in `All` group; TCP 443 from trusted groups to `naslos`; optional
  TCP 50000 for admin devices only); paste the key and choose **Connect**.
- **Key safety and management URL:** the key field is `type="password"`, is
  never echoed, logged or placed in URLs, and is cleared from component state
  on submit. An optional self-hosted management URL must be `https://`; the
  private-network SSRF opt-in is sent only when the operator explicitly checks
  it. NetBird Cloud is the default.
- **Immediate connect and status:** Connect is a service restart, not a reboot.
  While `ext-netbird` starts the page shows a pending state and polls `GET`
  until `connected`/`netbirdIp` appears. Status shows connected/disconnected/not
  set up (Connected requires `enabled`, so stale live fields during DELETE
  teardown render Not set up with the Connect form), the NetBird IP, service
  state, `lastApply`/`lastPoll`, the `https://nas.<domain>` dashboard URL when
  a managed domain exists, the raw-IP rescue URL and `<netbird-ip>:50000` Talos
  API address with the D8 certificate-warning caveat when no managed domain
  exists, management DNS / route / certSAN / Authelia errors, `setupKeyPending`
  and `cleanupFailed`. A connected node with `setupKeyPending` keeps its
  bounded poll until the banner clears. **Disconnect** (`DELETE`) requires
  confirmation and explains that server-side peer removal needs a NetBird API
  token, which Naslos does not store. Any node with `cleanupFailed` (enabled
  or disabled) or a disabled node with `setupKeyPending` shows **Clear cleanup**
  (confirmed DELETE) to clear a stuck cleanup record; a terminal
  `cleanupFailed` state does not auto-poll or claim to be Connecting…. Notes
  explain that the setup key is removed after enrolment and is only requested
  again if the peer or login is invalidated.
- **Add a phone or laptop:** connected status lists official NetBird client
  download steps (`https://netbird.io/download`) and repeats the managed-domain
  or raw-IP rescue caveat.
- **Advanced exposure selector:** install and configure exposure forms use the
  same three plain-language labels as Easy mode (Only at home, Home + my
  devices, Anyone on the Internet), gated by the catalog/app `levels`
  capability. Home + my devices is disabled with clear guidance when Remote
  access is not connected, when there is no managed domain, or when TLS is
  off; turning TLS off with Home + my devices selected falls back to Only at
  home so no invalid Private-without-TLS payload is submitted.

## Setup wizard (`/setup`)

The first-run wizard lives at
`ui/src/routes/setup/+page.svelte` with one component per step in
`ui/src/lib/components/setup/`. It is admin-only in practice because the shell
redirects an admin there while setup is incomplete and shows non-admins the
setup-in-progress notice instead (FR-EASY-04). The wizard is resumable: the
optional steps after **Storage** (Folders, People, Alerts, Remote access,
Backup, Apps) can be skipped; **Finish** is the terminal complete step with no
Skip action. Both `done` and `skipped` are persisted through
`PUT /api/setup/steps/{step}`. A reload opens the first step that is neither
done nor skipped (or **Finish** when all are done/skipped). The
stepper is keyboard-operable with `aria-current="step"`, moving to a step moves
focus to its heading, and step and job progress are announced through
`aria-live` regions. Settings keeps the E1 **Run setup again** entry.

| Step | What it does |
| --- | --- |
| Welcome | Health cards from the existing system, disk, app and VM endpoints: System (host name and Naslos/Talos/Kubernetes versions from `/api/system/version` + `/api/dashboard`), Storage (free disks and kinds from `/api/disks` plus pools), Apps (`/api/apps`) and Virtual machines (KVM from `/api/virt/capabilities`, RAM/cores from `/api/dashboard`). Each card has loading/error states and the checks can be retried. |
| Server basics | Saves the display name and display timezone through `PUT /api/system/settings` (`server` section of node settings, schema v7). The timezone seeds new-schedule defaults (the pool schedule modal derives its default UTC run-at from it) and the setup preview; normal timestamps stay browser-local, the display name is stored for future use, and Talos and stored schedule times stay on UTC. |
| Storage | Import existing pools, **Let Naslos decide** (Most space / Balanced / Most protection mapped to the planner's plans) or **Custom** (pick a plan; disk groups are shown for reference). See below for consent. |
| Folders | Presets **Documents**, **Photos**, **Media**, **Backups** and **Time Machine** created through `POST /api/folders` in the chosen pool. Existing folders are shown as already created. |
| People | Adds household accounts through the existing users API with the standard `naslos_users` group. |
| Alerts | Reuses the existing SMTP and ntfy settings components (including their test-send buttons) and points to Notifications after setup for more channels. |
| Remote access | Reuses the same guided `RemoteAccessFlow` as `/remote-access` (account links, setup-key instructions and policy, Connect with a pending poll, status, Disconnect, add-device steps). Admin-only; skippable and resumable like every optional step after Storage. |
| Backup | Describes Buddy and cloud backup; open them from Backup after setup; skippable. |
| Apps | Starter packs filtered against the live `GET /api/catalog` snapshot. Each pack lists only charts that exist right now; an app absent from the catalog is omitted and a pack with none is hidden. Install opens the existing Easy install dialog with its catalog defaults. |
| Finish | Shows per-step progress and calls `POST /api/setup/complete`, then opens the dashboard. |

### Storage consent

The storage step reads `POST /api/setup/plan` and, while a pool already exists,
shows the step as already set up with an explanation and a Continue action;
only import (and an explicit **Start fresh instead** choice) is offered there
(D11). The create flow ends at an **Almost done** summary naming the exact
pools, usable bytes and tolerated failures. Consent boxes are separate:

- one erase checkbox per data-bearing disk, labelled with the disk's **model
  and serial** (and device); ticking it adds that disk's serial to
  `eraseConsent`. A disk without data has no box, and an unticked disk is never
  sent — the request body is built by `buildCreateApplyRequest` in
  `$lib/easy/setup.ts` from the ticked serials only;
- a **Keep existing pools untouched** box when existing pools remain (import);
- **Start fresh** requires typing `start fresh` exactly (case and whitespace
  are not normalised) and consent for every data disk, including existing-pool
  members that have no signatures.

**Check drives first** maps to `checkDrives`. Applying posts to
`POST /api/setup/apply` and shows the returned job's step progress by polling
`GET /api/setup/jobs/{id}` with a progress bar and `aria-live` status. A
running-job `409` stays on the reviewed summary with an inline message and
keeps the operator's ticks; an expired or invalid consent token (`400`) clears
the ticks and refreshes the plan automatically ("Storage plan expired,
refreshed"); any other `409` (a changed disk/pool or a missing consent serial)
shows a clear message, re-plans automatically, clears stale ticks and returns
to the step so a stale token can never be retried. A `404`/`410` on the job
poll is terminal, while transient poll errors retry and clear when the job
responds again.

## Verification

Folders (package E4):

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

Setup wizard (package E3):

- Mocked Playwright: `ui/tests/setup-wizard.spec.ts` (welcome health cards
  and partial-failure retry, focus moves to each step heading,
  `aria-current="step"`, keyboard stepper activation, resume at the first
  incomplete step, skip, per-serial erase consent with no unticked serial
  sent, prototype-named serial safety, zero-data plan without `eraseConsent`,
  409 re-plan, running-job 409, expired-token refresh, exact start-fresh
  confirmation, import with the keep box, job progress polling and transient
  error recovery, folder presets and load-error retry, household user creation
  and partial-failure refresh, SMTP save and test-send, starter-pack filtering
  and Easy install defaults, installed-list retry,
  finish/complete/dashboard, and axe-clean scans of every distinct step layout
  in both themes; every API mocked with a preview skip guard).
- Rust: `node_settings::tests::a_v5_document_gains_server_settings_losslessly`,
  `node_settings::tests::a_v6_document_keeps_remote_access_and_gains_server_defaults_on_v7_migration`,
  `node_settings::tests::server_settings_are_validated_and_exported`,
  `server::tests::server_settings_round_trip_and_are_validated`,
  `server::config_import::tests::node_settings_skip_report_tracks_guard_changes_and_is_labelled`.

Easy Home and Easy Apps (package E5):

The mocked Playwright specs answer every API call with `page.route`, so they
run against a local `vite preview` build with no node or session (see
`ui/playwright.config.ts`, `mocked` project):

- `ui/tests/easy-home.spec.ts` — all five cards with links, per-card loading,
  error + Retry, empty states (including all backup sources answering `503`
  with no partial-failure note), degraded/locked/UPS/update variants, the
  no-update-check neutral state, the blocked-reason warn state (asserting
  "Up to date" is absent), partial notification-channel failures, backup
  source composition, non-admin degradation (admin-only endpoints mocked `403`
  and asserted never requested, plus the admin-only alert-settings note),
  Advanced dashboard unchanged, and axe scans in both themes.
- `ui/tests/easy-apps.spec.ts` — curated grid order, Advanced apps tabs
  unchanged, catalog/folder loading/error/empty states, domain loading,
  failure + Retry and no-base-domain states, app-detail empty state for both an
  empty body and a `404`, the
  enabled/browseable exact-mountpoint folder rule (including subfolder-only,
  disabled, non-browseable and NFS exclusion and the mixed-case plus
  supplementary-character code-point tie-break), registry-name mapping and
  disabled unregistered/locked/occupied
  folders, PUID/PGID override only with a folder, Local/Public exposure
  mapping, unsafe Public exposure with `auth: false`, Public and Private
  disabled when both auth and TLS are off (including when N4 reports Private
  support, with `localOnly: true` and no `level` posted), the disabled Private
  level with the **Needs Remote access** hint, both the `exposure.levels` and
  `exposure.level:
  'private'` N4 seams plus a `level: 'public'` fixture that still defaults to
  Local, privileged confirmation, install error handling, and axe scans of the
  grid and open dialog in both themes.

Remote access (package N5):

- Mocked Playwright: `ui/tests/remote-access.spec.ts` (not-set-up → key entry →
  pending → connected with a managed domain; password field and key-clearing /
  no-echo assertions; self-hosted URL validation with unchecked and checked
  private-network opt-in payloads; connected rescue without a managed domain;
  management errors and `setupKeyPending`; disabled stale-live-fields Not set
  up and Disconnected reconnect form; load retry and PUT error without echoing
  the key; confirmed Disconnect; disabled cleanup and enabled/disabled failed cleanup Clear cleanup with a
  PUT 409 and DELETE recovery and no auto-poll; connected `setupKeyPending` polling until
  cleared; non-admin admin-only message with no API call; wizard step 7
  sharing the flow and remaining resumable/skippable; Advanced install and
  configure exposure gating by capability, connection, managed domain and TLS
  plus TLS-off fallback to Local payloads; axe-clean page in both themes;
  preview-reachability skip guard).
  `ui/tests/setup-wizard.spec.ts` and `ui/tests/easy-home.spec.ts` were updated
  for the shared flow and `/remote-access` link.
