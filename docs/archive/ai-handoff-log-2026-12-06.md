# AI Handoff archive — pruned 2026-12-06 (node on 0.7.80)

Sections moved out of [`AI_Handoff.md`](../../AI_Handoff.md) when it was pruned
for the 1.0 roadmap: shipped-feature narratives, drills and release notes for
0.7.74 and older, and open items that a release has since resolved. Kept
verbatim for history; none of it describes the current deployed state.

## Resolved open items (verified on master at 0.7.80)

- Phantom image update (`fix/app-image-drift-stale-pods`, PR #224): shipped in v0.7.0.
- Helm field-manager conflict (`--force-conflicts` on app install/upgrade): shipped in v0.5.0.
- `index.html` Cache-Control: `ui/nginx.conf` sends `no-cache` for it.
- Audit remediation PRs #148-#154: merged and released long ago (the text described a 0.3.21 node).
- Authelia wait-for-LDAP: a chart-managed init container since 0.7.79 (PR #332).
- ldap3 `channel closed` reconnect: shipped in v0.7.61.
- PWA install support (released in 0.7.72, deployed): manifest,
  maskable/Apple icons, a same-origin service worker (network-first
  navigations with `/offline.html`; `/api`, `/authelia`, `/traefik` and `/mcp`
  are never cached) and an **Install app** action in the sidebar footer.

`.kilo/plans/` links below point at local, gitignored plan files; they do not
resolve on GitHub.

## Shipped — UI/UX overhaul (v0.4.1, 2026-11-20, was `feature/ui-ux-overhaul` PR #181)

The audited overhaul from
[`.kilo/plans/2026-11-20-ui-ux-review-and-overhaul.md`](../../.kilo/plans/2026-11-20-ui-ux-review-and-overhaul.md)
shipped in **v0.4.1**: a CSS-variable token layer with a
persisted light/dark theme (pre-paint bootstrap in `app.html`, toggle in the
sidebar footer and an Appearance card on `/settings`), ~34 hand-adapted Lucide
icons replacing every emoji, a grouped collapsible sidebar (longest-prefix
active match, `naslos:sidebar` persistence), shared `Modal`/`LoadingState`/
`EmptyState`/`ErrorState`/`StatusBadge` components (the 7 raw modals converted
or given `use:modal`), a `naslos.link` ink token because the brand primary
fails AA as dark-theme text, and an axe a11y spec (`@axe-core/playwright`
4.14.0, dev-only) scanning all 18 routes in both themes. Drilled green on the
`sha-90d24d3` build (revision 41, 65 passed), then **released as v0.4.1**
(2026-11-20): the version bump, tag and pack landed on master, all nine
images are digest-pinned from the release, and the node runs the release
(revision 44). Suite on the release: **67 passed, 9 skipped, 0 failed** —
the network API-contract tests now RUN (the 0.4.1 API serves `/api/network`)
and the vms capability-skips remain while the supervisor is parked (see
below).

## Live and drilled — QEMU hypervisor (v0.4.2; platform fixes on `fix/agent-mount-propagation`)

The full FR-VMT feature shipped in v0.4.0/v0.4.1 and is **enabled and drilled
end-to-end on the node** since v0.4.2 fixed the vmd startup panic (an explicit
rustls ring provider — the crate graph compiles both providers and never
installed one). `values-vm.yaml` sets `virt.enabled: true`; the supervisor
runs as the ninth image. The operator drill from docs/virtual-machines.md is
automated in `ui/vmd-drill.mjs` (freshen the session with the `setup` project
first) and **passed in full on 2026-11-20**: capabilities (KVM + NICs),
SSRF-refused private import (TEST-NET-1), 204 MB cloud-image import,
create/start (console preflight answers `vncPort` + per-boot password — the
listing never carries console credentials by design), graceful ACPI stop,
snapshot + restore while stopped, restore refused 409 while running,
force-stop, recursive delete, image cleanup.

The drill exposed **four platform defects**, all fixed on the branch
`fix/agent-mount-propagation` (deployed as drill builds, pending v0.4.3):

1. **Mount propagation** — the agent's host-root bind was `HostToContainer`,
   so chroot-created dataset mounts stayed pod-side; the chart bind is now
   Bidirectional (gotcha #5).
2. **vmd reconcile cancellation** — axum dropped the handler future when the
   client disconnected, aborting synchronous reconciles mid-flight; `apply()`
   now installs the config synchronously and spawns the reconcile detached
   (`rust/vmd/src/supervisor.rs`, test
   `apply_returns_before_reconcile_completes`).
3. **Stale agent hotfix command** — the live DaemonSet still executed
   `/hotfix-bin/naslos-agent` from an ancient kubectl patch that survived
   every helm upgrade (gotcha #15's class, second occurrence); the chart now
   pins `command: ["/app/naslos-agent"]` so the field is managed and any
   future out-of-band patch self-reverts. The leftover volume/mount was
   patched away once; `/var/naslos-hotfix` on the host is inert.
4. **VM delete was not recursive** — a VM dataset owns its snapshots, so a
   flat destroy failed with "filesystem has children" after any snapshot;
   `vm_detail_delete` now destroys recursively (regression test in
   `rust/api/tests/zfs_agent.rs`).

The same session surfaced and fixed **three buddy defects** (see the same
branch): self-send transport (loopback rewrite, gotcha #17), the replay-window
budget (gotcha #18), and the UI drills' dataset choice. The branch also adds
upstream image release detection for installed apps (FR-APP-27: registry
tag→digest drift, `new image` badge, forced re-pull on update). The branch needs
a **v0.4.3 release** to ship all of it.

## Shipped — MCP server (drilled on the node; PR #187, `feature/mcp-server`)

The MCP endpoint (spec `FR-MCP-01…07`, `SEC-17`; guide `docs/mcp.md`) is
implemented and **drilled end-to-end on the node** (2026-11-21): a stateless
Streamable HTTP server at `/mcp` **inside the `naslos-api` pod** — no new
image, Service or NetworkPolicy. Off by default (404 while disabled);
Traefik `Host && PathPrefix(/mcp)` without forwardAuth + the Authelia bypass
(placed before the `naslos_admins` two_factor rule); the chart-level
`mcp.available` kill switch removes both. Bearer tokens (`nmcp_…`,
SHA-256-hashed, constant-time compare, one-time plaintext reveal, optional
expiry, revocation) carry scopes `read < write < full`; `full` = admin
without 2FA. ~128 tools (declarative registry, one file per domain in
`rust/api/src/mcp/tools/`) dispatch through `internal_router` — the real
owner/user handlers with a synthetic `mcp:<token>` identity; the internal
router is never listener-mounted (regression tests sweep every route's auth
and a forged identity cannot bypass the layers). Destructive tools require
`confirm == the resolved target` before dispatch. Every call is audited
(`mcp_tool_call` line + the Settings recent-calls feed; arguments never
logged). `build_router` now composes `owner_routes()`/`user_routes()`.
Live drill: guard chain (401/Bearer challenge, foreign Origin 403, disabled
404, 10-fail backoff), initialize (serverInfo `naslos 0.4.4` from the
release facts), read-token `tools/list` (62 tools, all read-only) and
`tools/call` (dashboard/pool live data, `pod_logs` bounded snapshot),
scope and confirm refusals, token create/reveal-once/revoke through the UI
(the new Settings → MCP page, `bot` icon), `mcp.json` persistence across
restarts (lastUsed debounced flush survived the deploys). Node left with
MCP **disabled** and no drill tokens; the Playwright `mcp.spec.ts`
cleanes up after itself. Suite after the drill: **78 passed, 5 skipped,
0 failed** — includes the a11y spec, which surfaced a pre-existing master
defect now fixed in this branch: the installed-apps update badge's
aria-label did not contain its visible text (`label-content-name-mismatch`
on /apps, first visible once the post-0.4.3 UI reached the node).
Observed while drilling (not caused by the deploy, nothing touches 6443):
the **workstation→apiserver LAN path flaked** with intermittent
"Couldn't get current server API group list" / raw `/apis` 404s while
in-cluster access stayed healthy and Talos services reported 337h uptime;
retrying or using the browser path worked around it. Worth watching.


## Older production-instance notes

- **Earlier live drills (2026-11-29):**

  | Drill | Result |
  | --- | --- |
  | RAIDZ expansion + spare + special mirror (FR-STO-12/13/14) on a throwaway file-backed pool (the node has no free disk; topology changes run by hand, API/UI reporting + refusals checked; pool destroyed after) | PASS |
  | Per-user/group quotas (FR-QUO) on a test dataset | PASS |
  | ACL editor (FR-ACL-03/04/05) | FAIL on 0.7.72 (`acltype` reported as `posix`, #306) → PASS on 0.7.73 for preset, numeric access+default entries, recursive apply with confirmation, inheritance, effective-access preview and the FR-ACL-02 service-account guard; a file whose mask narrows its group entries could not be opened (`#effective:` getfacl suffix) → fixed in #308; re-drilled on 0.7.74, all PASS (masked file GET 200, preview reports the masked `r--`, recursive apply over the masked file 200, plain files unchanged) |
  | VM TPM 2.0 + disk import/export (FR-VMT-13/14) | PASS |
  | Windows 11 (UEFI + Secure Boot + TPM, NAT) from the ISO in `/var/mnt/Data/vms/isos/` | PASS: Setup passed the hardware check and reached "Installing Windows 11"; VM deleted, ISO kept |
  | Full Playwright on 0.7.73 | 125 passed / 3 failed / 23 skipped (2.6 min); the 3 failures (Chromium's untrusted-certificate diagnostic on the PWA worker fetch, the offline-fallback spec without an active worker, a heading locator whose default substring match also hit the "No virtual machines yet" `<h2>`; the page has one `<h1>`) → fixed in #309 |
  | Full Playwright on 0.7.74 | **127 passed / 0 failed / 26 skipped** (2.4 min) |

  Two earlier full runs (113 failed) were harness-induced: the drill's own
  scripted logins tripped Authelia's TOTP rate limit and the shared
  `storageState` session stopped being accepted ~2 min after login. Concurrent
  logins and app installs were shown NOT to invalidate a session, and the clean
  run had no Authelia inactivity/rate-limit lines. When drilling, use one login
  and never run ad-hoc login scripts alongside the suite.
- **Live Playwright before 0.7.72:** on 0.7.68 the full suite ran 117 passed /
  1 failed / 6 skipped; the failure and the apps skip were test contracts
  fixed in #291.
- **vmd image packaging defect (fixed in 0.7.62, PR #278):** every vmd image
  built since the 1.100 toolchain bump linked against the `rust:1.100-slim`
  builder's Debian 13 glibc 2.41 while the runtime stage is Debian 12
  (glibc 2.36), so the published 0.7.6 and 0.7.61 vmd images crash-looped with
  `version GLIBC_2.38 not found` (the node had been running an older drill
  build). `vmd/Dockerfile` now pins `rust:1.100-slim-bookworm`; the 0.7.62 vmd
  image (`7a223872…`) starts cleanly and revision 77 ran it.
- **Latest release:** `v0.7.74` (2026-11-29), deployed (revision 85);
  `naslos-install-pack-0.7.74.tar.gz` (+ `.sha256`) is attached with every
  image digest-pinned (pin commit `a8c6b18`, CI green), and the
  `Naslos-Installer` run for `naslos-v0.7.74` succeeded. Also released and
  deployed the same day: `v0.7.73` (release `2422f4f`, pins `2464239`) and
  `v0.7.72` (release `343f614`, pins `f1410e4`), both with their packs attached
  and installer rebuilds succeeded. CI on the 0.7.73 pin commit `2464239` was
  red only in `supply-chain`, because RUSTSEC-2026-0620 was published between
  the release-commit run (green) and the pin-commit run; the released images
  were built from the green commit and are not affected (stable rustc, no
  AVX-512 backend), so that install went ahead. #307 fixed the advisory on
  `master`, and 0.7.74 ships it. **0.7.67 was skipped:** its first run pushed the `:0.7.67`
  images, then the pack guard rejected a stale inline
  `openldap.image: …@sha256:` pin; a release bump must turn it back into the
  `:X.Y.Z` tag with the other pins. Tag only after CI on the release commit
  is green: the pack job refuses a commit whose CI has not finished.
- **0.7.1–0.7.62 deploy behavior:** `make install-vm` requires
  `VM_IP=<node-ip>` and installs `local-path` + the `naslos-talosconfig`
  Secret; Traefik uses namespaced RBAC watching the release namespace plus the
  shared/per-app namespaces; the production overlay renders no shared
  `/var/mnt` datasets PV/PVC; Authelia, Samba, NFS, OpenLDAP/backup and the
  upgrader policy are hardened; state/backup PVCs are kept on uninstall;
  git/DDNS egress is scoped to the API pod; base images and local-path are
  digest-pinned. Traefik still reads Secrets inside its watched namespaces
  (dynamic per-domain TLS names defeat a fixed allowlist); legacy
  shared-namespace app installs still hold the wildcard Secret and should move
  to per-app namespaces.
- **Dashboard ARC split (released and deployed in 0.7.65):** `/api/metrics`
  and `/api/dashboard` carry `memory.arcSize`/`arcMax` from the ZFS `arcstats`,
  and the dashboard shows `ZFS ARC …` plus `Apps & system …` beside the memory
  total (#281). Live since revision 78.
- **Deployed since 0.3.22:** per-app custom environment variables (FR-APP-26,
  #158; charts PR NaslosCharts#19/20) and automatic per-domain app CNAMEs
  pointing at a DDNS hostname (FR-DNS-09, #159/#161). Both live drills passed:
  env create/update/keep-secret/reserved-name/remove on `calibre-web`, and CNAME
  create/`409`/delete on OVH `shail.ovh` via a temporary `drill.shail.ovh`.
  Two OVH bugs were found and fixed during the drill: zone discovery must treat
  403 as an unowned zone and probe `/record?subDomain=` (the app key lacks the
  zone-root right). Also fixed the Helm 4 `--server-side=true` flags, the agent
  probe's invalid `insecureSkipTLSVerify`, and moved the Buddy store to
  `/var/mnt/ssd-storage/naslos-buddy`.

## Release notes 0.7.74 and older

  - `0.7.74` (2026-11-29) — the ACL editor tolerates `getfacl` `#effective:`
    comments and reads with `-E` (agent and API parsers), so mask-narrowed
    files open and the access preview reports the masked permission (#308);
    the PWA service worker stays quiet on an untrusted certificate and Install
    shows only with an active worker, with the Playwright console filter
    limited to Chromium's own certificate diagnostic (#309); clears
    RUSTSEC-2026-0620 (`curve25519-dalek` 5.1.0, `ssh-key` pinned to
    `0.7.0-rc.12`, OpenSSH interop tests) (#307).
  - `0.7.73` (2026-11-29) — the ACL editor accepts OpenZFS 2.x's reported
    `acltype=posix` (`posixacl` is only an input alias), so it no longer
    refuses every dataset (#306).
  - `0.7.72` (2026-11-29) — RAIDZ expansion by one disk, hot spares (not
    auto-activated: the zfs extension ships `zed` but nothing starts it) and a
    mirrored special vdev (#302); per-user/group ZFS quotas by numeric id
    (#303); POSIX ACL editor with presets, inheritance, recursive apply and an
    effective-access preview (#304); VM TPM 2.0 via `swtpm` and disk
    import/export (#305); PWA install support (#301); GPU and VM LAN-bridge
    design docs (#299, #300).
  - `0.7.71` (2026-11-28) — Buddy per-receiver snapshot protection and
    lineage-safe prune (a fan-out no longer destroys another receiver's base;
    `fullEvery` bounds incremental lineages; unreadable manifests fail safe);
    reboot/upgrade refused while replication or a Buddy restore runs (#297);
    DDNS provider credentials moved to the key-custody namespace with an
    idempotent migration (#296).
  - `0.7.70` (2026-11-28) — S3-compatible encrypted cloud backup (B2, S3,
    R2, MinIO): destinations, sealed chunks + signed manifests, resumable
    uploads, lineage retention, schedules, verify and restore into a new
    dataset, the `/backups/cloud` UI and chart egress policy (#293-#295).
  - `0.7.69` (2026-11-27) — `/api/network` lists Talos links by
    `metadata.id` and reads up/down from `linkState`/`operationalState`
    (unknown stays up), so the network page shows the node's links (#291).
  - `0.7.68` (2026-11-27) — UI redesign: shared design system and tokens, a
    responsive shell with a mobile drawer and skip link, shared page, form,
    table and state components, every page rebuilt with WCAG AA contrast,
    keyboard access and keep-last-data refresh handling (#284-#288); vmd
    runtime `dist-upgrade` clears CVE-2025-6020 (#289); vmd flushes each
    upload chunk before acknowledging it (#290).
  - `0.7.66` (2026-11-27) — the upgrader lock releases on a terminal Job
    (#282): `Complete`, `SuccessCriteriaMet` with no active pod,
    `Failed`/`FailureTarget` and a pod recorded only in
    `uncountedTerminatedPods` are terminal, so a finished upgrade can no
    longer block later upgrades, reverts or reboots.
  - `0.7.65` (2026-11-26) — the dashboard separates ZFS ARC from application
    memory (`memory.arcSize`/`arcMax`, plus history `memory.arc_bytes`), and
    the OpenLDAP image caps its soft nofile limit at 8192, eliminating the
    ~666 MiB idle connection table (PR #281).
  - `0.7.64` (2026-11-26) — the `/replication` page with zvol management on the
    pool page (PR #279) and raw encrypted replication (FR-ENC-07, PR #280): an
    encrypted source is sent `zfs send -w` into a destination the job creates,
    the replica key Secret is created create-only and loaded before the mount,
    and mixed chains, a full send into an existing encrypted replica, multi-root
    recursive trees and encrypted descendants in a plain tree are refused. The
    0.7.63 attempt published images but no pack and is superseded.
  - `0.7.62` (2026-11-24) — packaging fix: the vmd image is built in a
    Debian 12 builder (`rust:1.100-slim-bookworm`) so it runs on the Debian 12
    runtime instead of crash-looping with `GLIBC_2.38 not found`. No other
    behavior changes.
  - `0.7.61` (2026-11-24) — regression hotfix: Traefik's namespaced CRD
    provider watches the release namespace again (the UI/API/Authelia/MCP
    routes and the domain root 404'd without it), and the API reconnects a
    closed ldap3 channel instead of failing users/groups until a pod restart.
    No other behavior changes.
  - `0.7.6` (2026-11-24) — the in-place web upgrade from 0.7.0, carrying the
    0.7.1 security/data-integrity remediation and five live upgrade blockers:
    forced Helm field conflicts, Authelia's read-only LDAP ACL on upgrade, a
    10-minute readiness window, the bounded `/config` chown init container, and
    Samba `NET_BIND_SERVICE`. Operator actions: reissue MCP `write` tokens as
    `full`, migrate catalog charts off native Ingress, back up
    `buddy-identity.json` and the Buddy KEK Secret.
  - `0.7.0` (2026-11-22) — P0/P1 runtime completion: raw-key ZFS encryption
    with Secret custody and explicit unlock/lock, SMTP + syslog alerts,
    config import/restore (dry-run + apply), RBAC phase 2 and hash-chained
    audit v1, bounded 24 h/7 d/30 d reporting, and shadow-copy-compatible
    scheduled snapshots (schedule ownership in a ZFS user property; one
    schedule per dataset tree). Adds the `naslos-keys` namespace (retained on
    uninstall) and the `naslos-reporting` PVC. No default change for existing
    pools, shares or VMs. Known limits: RBAC only admins until Authelia
    admission; encryption has no passphrase/encrypted-send/in-place
    conversion; audit/reporting are v1; config import does not reinstall apps
    or credentials.
  - `0.6.0` (2026-11-22) — TrueNAS parity backlog P0/P1: per-dataset snapshot
    schedules with keep-N retention and per-pool scrub schedules (manual scrub
    included), local ZFS replication jobs, zvol lifecycle, dataset-encryption
    and ACL/NVMe-oF/iSCSI/NFSv3 designs, inert external-directory config,
    SSRF-guarded webhook alerts, secret-free config export, per-VM Secure Boot,
    opt-in SMB shadow copies/audit logging, and a docs-only RBAC/audit design.
    Five new catalog apps (73 total). No default behavior changes for existing
    pools, datasets, shares or VMs.
  - `0.5.2` (2026-11-21) — VM networking is NAT-only: the `macvtap` LAN mode,
  `nic` spec field and vmd netdev/tap hand-off are removed, and the wizard
  always renders port forwards. A Talos `BridgeConfig` host bridge remains the
  `[OPEN]` path for VMs that need a LAN address. Also speeds up the Apps page
  by resolving installed status per namespace (#205).
  - `0.5.1` (2026-11-21) — web-upgrader fix: the update check now offers the
    installed release while its Talos/Kubernetes pins are still pending, so a
    node that finished the Naslos step (0.5.0) can complete the pinned
    Talos v1.14.6 upgrade from the UI instead of reading "no newer release".
    The UI labels this case as a system upgrade, not a new release.
  - `0.5.0` (2026-11-21) — MCP server (spec FR-MCP/SEC-17) inside the API pod:
    a stateless Streamable HTTP endpoint at `/mcp` with scoped bearer tokens
    and a Settings → MCP page (PR #187). The release also moves the install
    target to Talos **v1.14.6** (talosctl pin and the Image Factory installer
    image; the running node stays on v1.14.5 until upgraded) and lands the
    dependency majors: Rust `sha2` 0.11, `getrandom` 0.4 and
    `ed25519-dalek` 3; UI `vite` 8 with `@sveltejs/vite-plugin-svelte` 7 and
    `@sveltejs/kit` 3 (`adapter-static` 4, TypeScript 6); the desktop wizard on
    Tailwind 4 and `vite` 8.
  - `0.4.4` (2026-11-21) — Apps speed and catalog views: the page opens on
    Installed, paints the last in-session list while revalidating, and
    `GET /api/apps` resolves release status concurrently with one
    status-only Helm read per app (8 at a time) instead of a serial
    two-call loop. The catalog adds grid, list, and compact layouts with
    the choice remembered in local storage, and the install form loads its
    domain data in the initial parallel request batch. PR #185.
  - `0.3.23` (2026-11-14) — per-app custom environment variables
    (`capabilities: [env]`, `naslos-env-<release>` Secret, checksum-driven
    rollout) and opt-in automatic app CNAMEs per domain (OVH ZoneDNS /
    Cloudflare, ownership/adoption/conflict rules, retries, 409 on referenced
    DDNS entries). Images now come only from public GHCR packages; the local
    registry is retired. Includes the OVH 403/apex-record zone-discovery fixes,
    the Helm 4 `--server-side=true` install fix, the agent probe cleanup, and
    the `/api/system/updates` disabled-shape fix. Live drills passed for both
    features; the full Playwright suite is green (61 passed, 2 skipped).
  - `0.3.22` (published, not yet applied) — audit remediation: Buddy-disabled
    installs answer 503 instead of aborting the API (#148); share paths reject
    symlinks (#149); notifications/DDNS pin the vetted address (#152); disabled
    accounts are excluded from Authelia's login (#154); share/user mutations
    report apply failures and roll back (#153); ZFS import requires a pool name
    (#151); Buddy KEK kept on uninstall, privileged quota from values, UI route
    pins the TLSOption (#150); `hickory-resolver` 0.26.3 (#147); audit report
    and remediation plan; handoff refreshed (#155). Catalog: Prowlarr's
    safer default is proposed in NaslosCharts #19 (still open, independent of
    the platform pack).
  - `0.3.21` (deployed) — per-path Authelia protection: an app with
    `exposure.auth: false` can keep selected prefixes behind Authelia via
    `protectedPaths` (a priority-100 `PathPrefix` route; the catch-all stays
    public). #145. Also enforces the per-app `ResourceQuota` on install and
    update (`validate_resource_quota`), so a chart whose requests/limits
    exceed `apps.isolation.quota` is rejected before Helm. #146.
  - `0.3.20` (deployed) — edit an installed app's resource requests/limits
    from the Installed drawer (`PUT /api/apps/{name}` values merge); the
    quota added in 0.3.21 validates it. #144.
  - `0.3.19` (deployed) — live app logs in the Installed drawer: the detail
    drawer streams a pod's logs (`GET /api/apps/{name}/pods` + the existing
    `/api/ws/logs`, tail 200 + follow) with pod/container pickers and a follow
    toggle; the API's per-namespace isolation ClusterRole gained `pods/log`
    `get` (audit-guarded). PR #142. Plan:
    `.kilo/plans/2026-11-10-app-drawer-live-logs.md`.
  - `0.3.18` (deployed) — owner-adjustable per-app namespace pool: the chart
    provisions 32 baseline slots but hands out 20 by default; Apps → Installed
    shows `used/limit` and raises or lowers the limit
    (`GET`/`PUT /api/apps/namespaces`, persisted in `APPS_POOL_CONFIG`). Also
    fixes the full-pool error text. PR #140. Plan:
    `.kilo/plans/2026-11-10-app-namespace-pool-limit.md`.
  - `0.3.17` (deployed) — fixes the 0.3.16 live-usage Forbidden
    error by granting read-only `pods` in the per-app isolation ClusterRole
    (bound by RoleBinding in each pool namespace only), guarded by an audit
    assertion. Same Installed rework as 0.3.16. PR #136.
  - `0.3.16` (deployed) — Apps → Installed rework: compact rows
    with live CPU/RAM/network from the kubelet `stats/summary`, catalog update
    badges with a one-click tracked upgrade, a right-side detail drawer with
    client-side sparklines, a background catalog refresh at `CHARTS_TTL`, and a
    read-only `naslos-api-node-metrics` ClusterRole/Binding. PR #134.
  - `0.3.15` (deployed) — a duplicate Install of an already-recorded app is
    rejected before namespace reservation with `app "<name>" is already
    installed; reconfigure or uninstall it instead`, instead of a misleading
    `no free per-app namespace` when the baseline pool is full. PR #133.
  - `0.3.14` (deployed) — app installs into a dedicated baseline namespace get
    their `<app>-internet` egress policy **before** the Helm wait (Bazarr and
    other apps whose first start calls the public network), with ownership
    labels, policy-only cleanup on failure, and an orphan sweep before
    namespace reuse and at startup. Public GHCR image references no longer trip
    gitleaks. PR #132. Plan:
    `.kilo/plans/2026-11-08-app-install-internet-egress.md`.
  - `0.3.13` (deployed) — SSO portal routes for promoted domains
    (FR-APP-15): `Manager::reconcile_routes` now calls
    `Router::reconcile_portals`, so `https://shail.ovh/authelia/` serves the
    Authelia portal instead of Traefik's 404 and Radarr/Sonarr (auth on) can
    redirect there. PR #131.
  - `0.3.12` (deployed) — numeric catalog values are coerced server-side
    (browser forms send PUID/PGID as strings), integer fields render as
    numbers, the install/configure forms offer a PGID group select
    (`naslos_users` 10000 / default 1000), and selecting a dataset defaults
    PUID/PGID to 10001/10000 so the app can read the dataset trees. PR #130.
  - `0.3.11` — multiple datasets per app (install and reconfigure),
    every attached dataset mounted at `/datasets/<name>` with a one-time
    `datasetsLayout: v2` migration, PVC quota 12, and the 12 dataset catalog
    charts bumped to `0.1.2`. The node had no dataset-carrying apps, so the
    migration had nothing to rewrite. Plan:
    `.kilo/plans/2026-11-08-multiple-app-datasets.md`.
  - `0.3.10` — public Traefik ingress
    (`networkPolicy.publicIngressCIDR`, needed for internet-facing app domains)
    and the SMB account-case fix.
  - `0.3.9` — per-app Internet access (default on) with a per-app
    `<app>-internet` NetworkPolicy; opt-out is enforced for isolated baseline
    apps. Plan: `.kilo/plans/2026-11-08-app-internet-access.md`.
  - `0.3.8` (superseded) — pool-backed app storage, `zd*` disk filtering, agent
    share-folder view, `naslos_users` supplemental group.

## Resolved or stale open items (verbatim)

- **Stale upgrader Job held the system-operation lock (fixed in 0.7.66,
  #282; deployed since revision 79):** the 0.7.6 upgrade Job finished its pod but Kubernetes left it at
  `SuccessCriteriaMet` with the pod only in `uncountedTerminatedPods` and no
  `succeeded` count, so `read_job_status` reported `pending` forever and every
  later upgrade/revert/reboot failed with "another system operation is
  starting". The stale Job was removed on 2026-11-27 so the 0.7.65 upgrade
  could start. 0.7.66 fixed the check and the node has carried it since the
  0.7.66 deploy (revision 79), so such a Job no longer blocks operations.

- **Phantom image update after an app upgrade (fixed on
  `fix/app-image-drift-stale-pods`, needs a release):** image drift counted
  every pod in the app namespace, including a lingering `Succeeded`/`Failed`
  pod from an earlier ReplicaSet. Calibre-Web kept offering an image update
  after it had already pulled the new digest, and each click restarted it
  again. Only `Running`, non-terminating pods count now. Deleting the stale
  completed pod clears the current badge until the fix ships.

- **App upgrades blocked by a Helm field-manager conflict (fixed on this
  branch, needs a release):** the image refresh's `kubectl patch` owned
  `imagePullPolicy`, so later app upgrades and their rollbacks failed
  (gotcha #19). App install/upgrade now pass `--force-conflicts`; ProjectSend,
  Sonarr and Prowlarr were repaired live on 2026-11-21 with the fixed flags
  (revisions 8, 9 and 12) and are deployed again. The node's API still
  predates the fix, so the next release must ship it before the next
  image-refresh cycle re-creates the conflict.

- **Audit 2026-11-11:** the full read-only audit is
  [`docs/AUDIT-2026-11-11.md`](../AUDIT-2026-11-11.md) with the ordered fix
  plan in [`.kilo/plans/2026-11-11-audit-remediation.md`](../../.kilo/plans/2026-11-11-audit-remediation.md).
  Open remediation PRs on the branch series: #148 (Buddy-disabled API crash),
  #149 (share symlinks), #150 (chart hardening), #151 (ZFS import body),
  #152 (SSRF pinning), #153 (apply failures), #154 (disabled accounts), plus
  NaslosCharts #19 (Prowlarr exposure default). The live node still runs
  0.3.21, so `AUD-2611-T6-1` (Buddy-disabled crash) remains live until the
  next release; do not probe `/api/buddy/v1/*` before then.

- **UI cache after upgrades:** `ui/nginx.conf` sends no `Cache-Control` for
  `index.html`, so an already-open SPA tab keeps the old bundle until a hard
  reload. Add `index.html: no-cache` plus immutable caching for
  `_app/immutable` in a follow-up release.
- **Audiobookshelf setup:** the old `/var/mnt/Data/ix-apps` tree is empty
  (0 files), so no old database/users were imported; the app starts fresh and
  the library path is `/datasets/audiobooks/AudioBooks`.
- **SMB account-case fix** is deployed (`v0.3.10`, PR #123); the live passdb
  was remediated manually on 2026-11-08.
- **External ingress:** the OVH router forwards 80/443 to `192.168.1.38`
  (verified by packet capture: public SYNs arrive). The durable fix
  (`networkPolicy.publicIngressCIDR: 0.0.0.0/0`) is deployed in `v0.3.10`;
  `https://search.shail.ovh/` is reachable externally.
- **Playwright** was rerun on 2026-11-20 against the v0.4.1 release
  (revision 44, all images released digests): **67 passed, 9 skipped,
  0 failed** — the full suite plus the `tests/a11y.spec.ts` axe scans
  (18 routes × both themes); the network API-contract tests now run against
  the 0.4.1 API, and the skips are the vms capability-skips (supervisor
  parked) plus the link-dependent network mutations. The same day's drill
  build (revision 41, `sha-90d24d3`) was 65 passed with the network contract
  test skipping against the then-0.3.23 API. A
  keyboard-only drill passed: sidebar collapse/expand via the toggle, modal
  focus trap + Escape + focus restoration, theme toggle `aria-pressed` round
  trip.
- **v0.4.1 release-drill defects (fixed on `fix/release-drill-defects`,
  PR open):** (1) the released vmd panicked at its first TLS handshake —
  both rustls crypto providers compiled, none installed; the node runs
  `virt.enabled: false` until the fix ships. (2) The API's uninstall treated
  a missing Helm release as fatal and stranded the app record — observed as
  `actual-budget` 409-blocking reinstall after a morning test cycle; the
  stale record was removed from `/var/lib/naslos/apps.json` inside the API
  pod (12 records remain) and the API restarted to reload it, which
  unblocked the apps spec. (3) `tests/auth.setup.ts` burned its first TOTP
  code when a run started in the same 30 s window as a previous login and
  Authelia's rejection notice auto-dismissed before it was read — two
  back-to-back suite runs failed at setup this way; space runs by one
  window until the setup hardening merges.
