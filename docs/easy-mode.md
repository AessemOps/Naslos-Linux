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
| **Updates** | `GET /api/system/updates` (existing web-upgrader state) | `/system` | Loading; error + Retry; update checks off; up to date; update available (ready or blocked with the API's reason) |
| **Alerts** | `GET /api/dashboard` (unhealthy pools, locked datasets), `GET /api/system/ups/status` (on battery, low battery, shutdown), plus the admin-readable notification channel settings (`/api/notifications`, `…/webhook`, `…/smtp`, `…/syslog`) for the delivery summary | `/notifications` | Loading; error + Retry when the baseline health reads fail; "No active alerts" when nothing needs attention; "N items need attention" listing each issue; admin-only channel summary (or "No alert channel is set up yet") |

Notes:

- There is no new alerts or home endpoint: the cards compose the existing
  read-only endpoints and keep the same RBAC. `/api/dashboard` and
  `/api/system/ups/status` are baseline-readable; the backup job lists,
  `/api/system/updates` and the notification channel settings are admin-only,
  so a non-admin sees an "Admin only" status on those cards instead of an
  error or an empty fetch.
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
  (catalog defaults, schema-derived `defaultValues`, exposure defaults,
  services, privileged flag), `/api/datasets` + `/api/shares` and
  `/api/domains`. The dialog installs with one click using the catalog's
  recommended values (`POST /api/apps` with `confirmed: true`,
  `values: defaultValues`, `baseDomain`, `datasets`, `env: []`). A catalog
  entry marked `privileged: true` requires the same explicit privileged
  confirmation as the Advanced wizard. Install failures are shown inline in
  the dialog; a successful enqueue is tracked by the existing app-jobs drawer.
  Loading, error (with Retry) and empty states exist for the catalog, the app
  detail, folders and domains.
- **Folder picker instead of the dataset picker.** The Easy dialog lists
  folders derived UI-side from the existing APIs: a folder is a dataset that
  has an SMB share (the same "datasets with a share are folders" rule as the
  E4 `/api/folders` listing). The share path is matched to the deepest dataset
  mountpoint containing it; non-SMB shares do not count. Multiple selection is
  allowed, the selection is sent as `datasets` (registered dataset names), and
  the empty state links to `/shares` (Folders). This package does not depend on
  the unmerged `/api/folders` endpoint.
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
  local-only as a fail-safe. Authelia rules are unchanged at every level.

## Verification

The mocked Playwright specs answer every API call with `page.route`, so they
run against a local `vite preview` build with no node or session (see
`ui/playwright.config.ts`, `mocked` project):

- `ui/tests/easy-home.spec.ts` — all five cards with links, per-card loading,
  error + Retry, empty states, degraded/locked/UPS/update variants, backup
  source composition, non-admin degradation, Advanced dashboard unchanged, and
  axe scans in both themes.
- `ui/tests/easy-apps.spec.ts` — curated grid order, Advanced apps tabs
  unchanged, catalog/folder loading/error/empty states, the SMB-share folder
  rule, Local/Public exposure mapping, the disabled Private level with the
  **Needs Remote access** hint and the N4 capability seam, privileged
  confirmation, install error handling, and axe scans of the grid and open
  dialog in both themes.
