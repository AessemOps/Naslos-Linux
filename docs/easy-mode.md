# Easy mode

Easy mode is the household-facing view of one Naslos UI (decision D10): a
short navigation (Home, Folders, Apps, Remote access, Backup, Users,
Settings) and plain-language pages that compose the existing APIs. Easy mode
only hides and composes UI; the API and RBAC are unchanged. The per-user
Easy/Advanced toggle lives in the sidebar footer and is stored server-side
(see [spec.md](spec.md#319-easy-mode-and-first-run-setup-fr-easy)).

Package E1 provides the shell, setup state and toggle; package E4 owns
Folders; packages N2/N5 add Remote access (NetBird). This section documents
**Easy Home and Easy Apps** (package E5, FR-EASY-20…22). It is self-contained
so the other Easy packages can add their own sections beside it.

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
| **Remote access** | None yet — NetBird enrolment and status are packages N2/N5 | `/dns` (the Easy navigation's Remote access target until N5 ships the page) | Always "Not set up" for now, with loading/error plumbing ready for N5 to plug in a status source; no NetBird API is invented here |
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
| **Home + my devices** | Private | `localOnly: false` and `level: "private"` — **disabled** with the visible hint **Needs Remote access** until the API (N4) reports support |
| **Anyone on the Internet** | Public | `localOnly: false` |

  The mapping lives in `ui/src/lib/easy/exposure.ts`. `privateExposureSupported`
  is the single place that turns the Private level on once the catalog/apps
  exposure payload reports the D9 `level` (or a `levels` capability list);
  Local/Public omit `level` so the current API contract is untouched. TLS,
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

## Verification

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
