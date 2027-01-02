<p align="center">
  <img src="banner.png" alt="Naslos: a NAS on stock Talos Linux" width="820">
</p>

<h1 align="center">Naslos</h1>

<p align="center">
  A NAS appliance for people who still want to upgrade their OS.<br>
  ZFS, shares, single sign-on, apps and virtual machines on <b>stock Talos Linux</b>.
</p>

<p align="center">
  <a href="https://github.com/AessemOps/Naslos-Linux/actions/workflows/ci.yml"><img src="https://github.com/AessemOps/Naslos-Linux/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/AessemOps/Naslos-Linux/releases"><img src="https://img.shields.io/github/v/release/AessemOps/Naslos-Linux" alt="Latest release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/AessemOps/Naslos-Linux" alt="AGPL-3.0"></a>
  <a href="docs/README.md"><img src="https://img.shields.io/badge/docs-read%20the%20manual-blue" alt="Documentation"></a>
</p>

Naslos turns one machine into a storage box you can run from a browser. The
operating system is stock [Talos Linux](https://www.talos.dev/): immutable,
API-managed, and still upgradable with `talosctl upgrade`. Everything Naslos
adds (ZFS, sharing, identity, apps, backups, monitoring) is shipped as a Helm
chart, a Kubernetes workload, or an Image Factory schematic (ZFS + NetBird
extensions). Nothing is forked.

## Why Naslos

- **Storage first.** Pools, datasets, zvols, snapshots, scrubs, SMART health and
  scheduled self-tests, local replication, and dataset encryption, all driven
  from the UI or the API.
- **A real identity layer.** Authelia SSO over OpenLDAP, 2FA for admins, Samba
  password sync, per-request roles, and a hash-chained audit log.
- **Apps that route themselves.** Install from a git-backed catalog and the app
  gets a Traefik route, TLS, optional Authelia auth, and its own namespace.
- **Boring to operate.** A desktop installer, resumable install state, config
  export/import, web upgrades with rollback, and documented recovery paths,
  including [recovering a locked-out administrator](docs/operations.md#account-recovery-administrator-lockout)
  from the installer recovery ZIP. The [user manual](docs/user-guide.md) walks
  through install, first setup, everyday use, disk replacement, encryption
  unlock, remote access and recovery.

## What you get

### Storage

- **ZFS pools and datasets.** The official `siderolabs/zfs` extension, pool
  import at boot, a topology advisor (mirror / RAIDZ1 / RAIDZ2), best-practice
  tuning (`ashift=12`, `compression=zstd`, `xattr=sa`, `acltype=posix` —
  OpenZFS's reporting name; `posixacl` is an input alias — `atime=off`), and
  discovery of pools already on disk via `zpool import`. Edit an existing
  dataset's compression, recordsize, atime, quota, refquota, reservation,
  `special_small_blocks` and snapdir through an allow-listed API, and browse
  its snapshots to create, hold, release, clone or destroy them.
- **Guided storage setup.** A read-only planner (`POST /api/setup/plan`)
  groups free disks by media kind (HDD vs SSD/NVMe) and similar size, offers
  `most-space`, `balanced` and `most-protection` layouts with usable bytes,
  tolerated failures, unassigned-disk reasons and unsafe-layout warnings, and
  lists importable pools with their datasets, shares, apps and VMs. Applying a
  plan (`POST /api/setup/apply`) is an admin-only audited background job bound
  to a short-lived HMAC consent token over the exact plan, disk serials and
  existing-pool set; it re-validates before every step, refuses a changed disk
  or pool set, requires explicit erase consent by serial, never touches
  existing pools without the exact typed start-fresh confirmation, and can run
  SMART short tests first (FR-SETUP; the `/setup` wizard drives it).
- **Grow or repair a pool without rebuilding it.** Widen a RAIDZ vdev by one
  disk (OpenZFS RAIDZ expansion, with live progress), add a hot spare with
  optional **auto-replace** (the extension ships `zed` but starts no ZED
  service, so the API watcher consumes an `AVAIL` spare for a faulted disk on
  an opted-in pool — two consecutive checks, never during a scrub/resilver,
  never twice), replace a failed disk, take a member offline/online, and attach/detach a
  mirror leg from the pool page, with live scrub/resilver progress and the pool
  name typed for destructive actions. Add a mirrored special (metadata) vdev
  with a `special_small_blocks` dataset option, and add or remove a separate
  log (SLOG/ZIL) vdev. A cache (L2ARC) disk is supported at pool creation.
- **Encryption at rest.** ZFS native encryption is created with the dataset,
  either raw-key (the API generates the 32-byte key into a Secret in
  `naslos-keys`) or passphrase-keyed (supplied once, never stored, re-entered
  after every boot); an administrator explicitly unlocks after boot (no
  auto-unlock). Replication of a raw-key encrypted dataset is raw-only
  (`zfs send -w`), creates the replica, and unlocks it with the copied source
  key; a passphrase-keyed source has no key Secret to copy, so it is refused.
  Shares and apps on a locked dataset are refused on create/edit and skipped on
  reconcile (with a visible status and a dashboard "N datasets locked" banner),
  then restored automatically on unlock. Raw Buddy sends and migration tooling
  are `[OPEN]` (see
  [docs/dataset-encryption.md](docs/dataset-encryption.md)).
- **Block volumes (zvol).** Create, list, resize, and delete zvols through a
  validated API and agent surface: growth-only resize, in-use refusals, no
  arbitrary properties. iSCSI export is `[OPEN]` (see
  [docs/iscsi.md](docs/iscsi.md)).
- **Snapshots on a schedule.** Hourly, daily, or weekly tasks per dataset with
  keep-N retention and optional recursion, named in the SMB previous-versions
  format and owned through a ZFS user property. Per-pool scrub schedules,
  "scrub now", and last/next-run results live on the pool page. Manual
  snapshots show exact used/referenced bytes, hold tags and schedule ownership;
  destroying one needs the full `dataset@snapshot` typed, and a held or cloned
  snapshot is refused. Rollback needs the exact snapshot name, refuses newer
  snapshots unless confirmed, and never silently destroys a schedule-owned,
  held or cloned one; clones can be promoted in the same pool.
- **Replication.** Async dataset-to-dataset `zfs send`/`receive` on the same
  node: GUID-based incrementals, recursive sends, cancellable jobs, live
  progress and history, and prefix-scoped destination retention that never
  touches user snapshots.
- **Cloud backup.** Send a dataset to Backblaze B2, Amazon S3, Cloudflare R2 or
  MinIO as encrypted chunks plus a signed manifest: GUID incrementals, a
  lineage-preserving retention policy, resume after an interruption, restore
  into a new dataset with a one-pass preflight, structure/content verification,
  scheduled fan-out to several destinations, and an optional LAN/private
  endpoint allowlist. The bucket never holds plaintext or a dataset key (see
  [docs/cloud-backup.md](docs/cloud-backup.md)).
- **Buddy backup.** Push encrypted, zero-knowledge backups to another Naslos
  node. The receive dataset is chosen in the UI and validated through the
  agent; receive settings are API-owned and survive a web upgrade (see
  [docs/buddy-backup.md](docs/buddy-backup.md)).
- **Disaster recovery.** Schedule a sealed, secret-free copy of the node
  configuration to a cloud destination and/or Buddy peers with retention, alert
  on failures, restore it through the config import flow, and track an escrow
  checklist for the identity/KEK and recovery material (see
  [docs/disaster-recovery.md](docs/disaster-recovery.md)).
- **Disk health.** Per-disk SMART (read-only health reads, standby-safe) plus
  ZFS vdev state and error counters, with temperature and wear threshold alerts.
  Scheduled weekly short / monthly long SMART self-tests run per disk (editable,
  never during a scrub or resilver), show their last result in the page, and
  alert once on failure.
- **UPS power management.** A network NUT client watches an external UPS over
  TCP 3493 and shuts the node down gracefully — stop VMs, scale apps down,
  flush and power off through Talos — on a battery-percent or on-battery-time
  policy, with on-battery/low-battery/comms-lost alerts and a cancel when power
  returns. There is no USB handling and no privileged pod; the UPS host is an
  API-owned setting and egress is opt-in with `networkPolicy.upsCIDR` (see
  [docs/ups.md](docs/ups.md)).
- **Per-user and per-group quotas.** Limit how much a directory user or group
  can store in a dataset from the pool page, listing per-id usage and setting or
  clearing a quota. Talos has no NSS/LDAP, so quotas are stored and read by
  numeric uid/gid and the API resolves directory names for you (FR-QUO).

### Sharing and identity

- **SMB, NFSv4, and Time Machine.** Time Machine runs over SMB with the fruit
  VFS; AFP is not served. NFSv3 is a documented no-go for now (see
  [docs/nfsv3.md](docs/nfsv3.md)).
- **Shadow copies and auditing.** Per-share SMB previous versions come from ZFS
  snapshots, and optional `full_audit` logging records share operations.
- **POSIX ACL permissions editor.** A share-page editor shows the live
  owner/group/mode and access/default ACLs, applies one of four allow-listed
  presets (`private`, `group-read`, `group-write`, `public-read`) with optional
  LDAP groups, directory inheritance and a confirmed recursive apply, and
  previews a user's effective access with the share-level and filesystem-ACL
  layers named. Writes go through the privileged agent (`getfacl`/`setfacl`),
  are refused unless the dataset is `acltype=posix` (`posixacl` is accepted as
  an input alias; OpenZFS reports `posix`), enforce the
  service-account lockout guard, and are audited (see [docs/acl.md](docs/acl.md)).
- **Single sign-on.** Authelia over OpenLDAP with 2FA for `naslos_admins`, and
  Samba password sync so the same account works on the web and on the network.
  Every user can change their own password from **Account** (current password
  verified, per-uid backoff, audited) and enrol TOTP/WebAuthn there. When the
  Notifications SMTP relay is configured, Authelia's enrolment e-mail uses it;
  otherwise the filesystem notifier remains the fallback
  (see [docs/identity-sso.md](docs/identity-sso.md)).
- **Roles and audit.** Roles are derived per request from trusted SSO groups
  (read-only < operator < admin, `naslos_users` baseline) by one per-route
  middleware (Phase 2 keeps every owner route admin). The audit log is
  append-only JSON Lines with a SHA-256 hash chain, fail-closed begin/end
  records, redaction, bounded retention, and admin-only query/verify/export
  routes (see [docs/rbac-audit.md](docs/rbac-audit.md)).
- **Logs and terminal.** Stream logs and open an interactive shell (`bash` by
  default; `sh`/`ash`/`zsh` where installed) in any pod from the UI.

### Apps and machines

- **App catalog.** Install from git-based chart sources (official and
  user-added) with schema-driven forms. Installs, upgrades, and uninstalls run
  as background jobs with live progress. The Installed tab shows live CPU, RAM,
  and network usage, update badges (one-click per app or **Update all**),
  and newly released upstream images for floating tags; applying an update
  forces a re-pull. The catalog refreshes in the background.
- **Exposure that fits the app.** A subdomain route, TLS with wildcard ACME
  certificates, Authelia auth, protected paths, and three exposure levels —
  Local (LAN only), Private (LAN plus NetBird peers: an A record to the
  NetBird IP plus a LAN+NetBird allowlisted route, never a public record) and
  Public (the existing public CNAME path) — are all UI settings. Per-app
  environment variables live in a Kubernetes Secret mounted only into the
  app's main container, and a base domain can opt into automatic per-app
  CNAMEs for Public apps pointing at a DDNS hostname (see
  [docs/app-catalog.md](docs/app-catalog.md) and
  [docs/dynamic-dns.md](docs/dynamic-dns.md)).
- **Remote access (NetBird).** API-owned NetBird settings with admin-only,
  audited `GET`/`PUT`/`DELETE /api/remote-access/netbird` endpoints: one-off
  setup key kept only in a key-custody Secret and a private 0600 patch file,
  guarded `--mode=try` apply with revert, a document replacement that drops
  the key after `wt0` appears, `ext-netbird`/`wt0` status and lost/restored
  alerts. With a managed domain the API publishes `nas.<domain>` A → NetBird
  IP and Private app hosts A → NetBird IP through the existing
  OVH/Cloudflare providers and serves LAN+NetBird-CIDR-restricted dashboard
  and Private app routes; without one it offers raw-IP rescue access. The
  shared Remote access page (`/remote-access`, also the setup wizard's step 7)
  guides account creation, a one-off setup key auto-assigned to the `naslos`
  group, and the recommended access policy (dedicated `naslos` group, never
  the built-in `All` group; TCP 443 from trusted devices to `naslos`, optional
  TCP 50000 for admin devices only), Connect with a pending poll, status and
  rescue details, errors, confirmed Disconnect (or Clear cleanup for a stuck
  failed cleanup), and add-device steps; it is admin-only and never echoes or
  logs the key. Without a managed domain it offers raw-IP dashboard and
  `<netbird-ip>:50000` Talos API rescue access; Private apps never get a
  public record. The Advanced install and exposure forms use the same
  plain-language levels and gate Home + my devices on the capability and a
  connected Remote access with a managed domain, falling back to Only at home
  when TLS is turned off. See [docs/netbird.md](docs/netbird.md) and the
  [remote access chapter](docs/user-guide.md#remote-access-netbird).
- **Virtual machines.** A first-party QEMU/KVM supervisor (`rust/vmd`): VM
  datasets under `<pool>/vms/<name>` with quota equal to the declared disk,
  UEFI/BIOS with optional Secure Boot and an optional TPM 2.0 (`swtpm`; the
  Windows 11 combination is UEFI + Secure Boot + TPM), NAT with editable port
  forwards or opt-in **LAN mode** (attach a guest to a pre-existing Talos
  `BridgeConfig` host bridge over a dedicated second NIC or VLAN; off by
  default — `virt.lanBridges` empty — and a LAN guest is a peer on your
  physical network, outside Traefik/Authelia, able to reach other LAN hosts
  and hostNetwork listeners), a browser console (noVNC over an owner-gated
  websocket bridge),
  cloud-init NoCloud seeds (keys only), an ISO/cloud-image library with chunked
  browser upload and SSRF-guarded URL import, disk import (qcow2/raw/vmdk/vdi/
  vhdx with a fixed allow-list) and stopped-VM disk export, and ZFS
  snapshots/rollback per VM (see
  [docs/virtual-machines.md](docs/virtual-machines.md)).
- **File browser API and broker.** `naslos-files` (`rust/files/`) plus the
  `/api/files/*` routes in `naslos-api` implement the file browser backend:
  worker-process isolation, LDAP identity resolution, `openat2`-confined
  paged listing, streamed Range/ETag downloads and ZIP64 folder archives,
  safe previews, resumable 8 MiB chunk uploads, per-user trash with a 30-day
  purge, cross-dataset move/copy jobs and the quiesce hook (see
  [docs/files.md](docs/files.md)); download-only **share links** (isolated
  `/s` listener on `:8081`, hashed 256-bit tokens, optional Argon2id password,
  expiry/download limits, LAN/NetBird route with LAN+NetBird `ipAllowList`,
  admin-opted-in public `share.<domain>` reach, My links plus admin/public
  reach controls) are implemented (B1, FR-LINK). Per-dataset extraction and
  index (C2) is implemented with an unprivileged extractor sidecar
  (Tesseract OCR in nine languages, PDF/DOCX/XLSX/PPTX/ODF/EPUB parsers), a
  SQLite FTS5 + `sqlite-vec` 0.1.9 index per dataset, change detection, load
  control, dry scan/cloud consent and an admin **Dataset indexing** section.
  Search and cited Ask (C3) are implemented: `POST /api/search` searches one or
  all readable datasets with per-dataset reciprocal-rank fusion and a live
  per-user worker permission check on every hit, `POST /api/search/ask` streams
  cited answers over SSE from permission-checked passages, and the `/search`
  page (available to non-admins) provides keyword/semantic results, fallback
  notices, paging and browser-only Ask turns with prompt-injection-safe plain
  text rendering and Naslos-built file links. Model connections (OpenAI,
  Mistral, Gemini, OpenRouter, Ollama or a custom OpenAI-compatible endpoint)
  are implemented with write-only keys and a chart-enforced egress policy; see
  [docs/search.md](docs/search.md).
- **A light and dark UI.** Svelte 5 + Tailwind design tokens, self-hosted Fira
  Sans/Fira Code, a persisted theme with a no-FOUC bootstrap, a grouped
  sidebar with a responsive off-canvas drawer, shared
  modal/loading/empty/error/status components, and an axe-core WCAG 2.x scan of
  every route in both themes in the e2e suite (see
  [docs/ui-design-system.md](docs/ui-design-system.md)). The UI is also
  installable as a PWA: a web app manifest, maskable and Apple touch icons, a
  same-origin service worker with an offline fallback, and an **Install app**
  action in the sidebar (with Add to Home Screen guidance on iOS).
- **File browser UI and role-filtered navigation.** The `/files` page works in
  both Easy and Advanced modes with a dataset picker, folder breadcrumbs,
  table/grid views, multi-select, keyboard navigation, drag-and-drop resumable
  chunked uploads with pause/resume/cancel and reload recovery, safe previews
  (HTML/SVG always download), mkdir/rename/copy/move/delete operations, a
  restorable 30-day trash and a **My links** share-link manager with one-time
  URLs. Datasets, Folders and Shares link to it. Non-admin accounts see only
  Dashboard, Files, Search and Account in the sidebar; administrators keep the
  existing navigation with Files and Search added. The UI is implemented
  against the `/api/files/*` contract in
  [`docs/api.md`](docs/api.md#file-browser-and-share-links-fr-filefr-link)
  with a fully mocked Playwright suite (`ui/tests/files.spec.ts`); the file
  API/broker (A2), the share-link backend (B1, FR-LINK) and the Search/Ask UI
  (`ui/tests/search.spec.ts`) are implemented.
- **Easy mode and first-run setup.** A per-user Easy/Advanced toggle in the
  sidebar footer switches between a short household navigation (Home, Files,
  Search, Folders, Apps, Remote access, Backup, Users, Settings for admins; non-admins
  see only Dashboard, Files, Search and Account in both modes) and the full
  grouped sidebar; the choice is stored server-side per uid so it follows the
  user across browsers. New installs default to Easy and send admins to a skippable
  `/setup` first-run wizard until setup is complete, while a node that already
  has a pool is seeded as set up in Advanced. The wizard checks the node's
  health (system, free disks, apps, VM support), saves the server display name
  and timezone, then walks through storage (import existing pools or let the
  planner choose Most space / Balanced / Most protection, with an "Almost done"
  summary, a separate erase checkbox named by model and serial per data disk,
  a keep box, and an exact typed `start fresh` confirmation), folders (presets),
  people (household accounts), alerts (email or ntfy with test-send), a
  guided remote-access setup sharing the `/remote-access` flow, backup
  guidance, starter-pack apps filtered against the live catalog, and a finish
  progress step. The optional steps after storage (folders, people, alerts,
  remote access, backup, apps) can be skipped and finish is the terminal
  complete step; the wizard resumes at the first incomplete step, and every
  storage-submitting step is re-planned on a 409. Setup state and the server
  display name/timezone live in API-owned node settings and are included in the
  config export; Easy mode only hides and composes UI, leaving the API and RBAC
  unchanged. The Easy **Folders** page creates a folder as one composed object
  — a ZFS dataset, an enabled browseable SMB share (optional Time Machine), an ACL permission
  preset ("Only me", "Household can read", "Household can read and write") and
  optional daily versions — through a preset wizard (Documents, Photos, Media,
  Backups, Time Machine), rolls every step back if a later one fails and
  reports anything left behind, lists non-folder datasets as advanced items,
  and deletes only after typing the folder name through the existing
  share/dataset guards (see [docs/easy-mode.md](docs/easy-mode.md)).
  Easy **Home** shows plain-language health cards for storage health
  and capacity, the latest Buddy/cloud/replication backup, remote access
  (including the raw-IP rescue explanation when no managed domain exists),
  software updates and an alerts summary, each with loading/error/empty states
  and a link to the right page.
  Easy **Apps** is a curated catalog grid with one-step install, a folder
  picker built from datasets that have an SMB share, and exposure in plain
  words — Only at home, Home + my devices (enabled when the API reports the
  exposure `levels` capability; the N4 API does) and Anyone on the Internet —
  mapped onto the exposure level model (see [docs/easy-mode.md](docs/easy-mode.md)
  and the [first setup chapter](docs/user-guide.md#the-first-time-setup-wizard)).

### Operations and automation

- **Dashboard and metrics.** A live metrics API (`/api/metrics`) with CPU
  detail (model, per-core load and frequency, load averages, temperature when
  the hardware exposes it), plus bounded 24 h / 7 d / 30 d reporting from an
  embedded store. No bundled metrics stack.
- **Alerts that reach you.** ntfy push, a generic JSON webhook, SMTP email, and
  RFC 5424 syslog, each with its own event routing and severity floor for
  backup, ZFS/agent health, VM events, and capacity. Pool-usage thresholds
  (default 80/90/95 %, editable), dataset-quota near-full and scrub-error alerts
  fire once per crossing with persisted hysteresis, and every job failure that
  has no more specific event raises a `job_failure` alert (see
  [docs/notifications.md](docs/notifications.md)).
- **Config export and import.** Download a versioned, secret-free JSON snapshot
  of shares, snapshot/scrub, Buddy and cloud schedules, cloud destinations
  (without credentials), domains, DDNS entries (without credentials), app
  records, and registered app datasets. Restore goes through
  a strict dry-run plan and an explicit apply. Import never injects credentials
  or trusts exported IDs, and never deletes unrelated records (see
  [docs/api.md](docs/api.md#system-config-exportimport-fr-cfg-see-specmd-315)).
  This is application config, not the installer recovery ZIP.
- **Network changes from the UI.** Day-2 host link addressing, MTU, and DNS
  changes are applied with a machine-side `--mode=try` guard, an API watchdog,
  and a saved-config revert (see
  [docs/deployment.md](docs/deployment.md#day-2-network-changes-fr-net)).
- **MCP for AI assistants.** A Streamable HTTP endpoint at `/mcp` inside the
  API, off by default, with scoped bearer tokens (read / write / full), a
  `confirm` guard on destructive tools, audited calls, and a Settings page (see
  [docs/mcp.md](docs/mcp.md)).
- **AI model connections for search.** One OpenAI-compatible client for
  embeddings and chat completions with verified presets (OpenAI, Mistral,
  Gemini, OpenRouter, Ollama, custom), write-only API keys in `naslos-keys`
  Secrets, a connect-time pinned egress policy (public HTTPS 443, or an
  explicit private opt-in limited to `nodeCIDR`/Naslos app Services), and an
  always-rendered `naslos-api-ai-egress` NetworkPolicy. Naslos runs no model
  runtime or GPU: an operator supplies cloud API keys or a reachable local
  Ollama/OpenAI-compatible server. Settings → Model connections includes a
  "Test connection" that checks the embedding dimension and a short answer,
  plus the **Dataset indexing** controls (settings, dry scan, explicit
  provider+dataset cloud consent, Cloud/Local badge, monthly token cap, index
  status/delete) for C2, plus the C3 Search page and streamed cited Ask; see
  [docs/search.md](docs/search.md).
- **Web upgrades.** Installer-provisioned nodes update Naslos, then Talos, then
  Kubernetes from Settings → System: verified release packs, one operation at a
  time, etcd snapshots, Helm rollback, A/B rollback detection, and a progress
  panel that survives the reboot (see
  [docs/installer-contract.md §7](docs/installer-contract.md#7-web-upgrades-fr-upd)).
- **Release engineering.** Every PR runs the full gate sweep, supply-chain scan,
  secret scan, and a Docker build of every image with a CVE gate and SBOM. A
  semantic `vX.Y.Z` tag pushes all 10 images to `ghcr.io/aessemops/naslos-*` and
  publishes the install pack with every chart image pinned by digest
  (`FR-INSTALL-13`, see [docs/deployment.md](docs/deployment.md)).

## Architecture

```
rust/agent/  Rust DaemonSet, privileged: the only process that runs zpool/zfs via chroot /host
rust/api/    Rust API: Talos/K8s/ZFS orchestration + buddyctl/buddy-receiver
rust/vmd/    Rust QEMU/KVM supervisor (naslos-vmd), privileged and QMP-controlled
rust/identity/ shared LDAP identity client + primary-group helpers (Samba/files)
rust/files/  Rust file broker + extractor sidecar/index (naslos-files, FR-FILE A1–A3, FR-LINK B1, FR-RAG C2)
ui/          SvelteKit + Tailwind: dashboard, wizards, terminal, VM console
charts/      naslos umbrella chart (api, ui, agent, vmd, files, openldap, samba, nfs, terminal, Traefik/Authelia)
samba/       Samba image + config
nfs/         NFS-Ganesha image + config
terminal/    web-terminal image
vmd/         naslos-vmd image (QEMU supervisor runtime)
files/       naslos-files image (broker + unprivileged extractor sidecar/index: Tesseract/Poppler/sqlite-vec; FR-FILE/FR-LINK/FR-RAG C2)
openldap/    OpenLDAP SSO image (identity store; the workloads live in charts/naslos)
bootstrap/   schematic (ZFS + NetBird) + ISO generator, Cilium manifest, VM + installer machine-config patches
scripts/     deploy-vm.sh, render-cilium.sh, build-install-pack.sh, audit.sh
.github/     CI + release workflows (gate sweep, image push, digest-pinned pack)
docs/        architecture, spec, API, storage, identity, catalog, installer contract, ops docs
```

The agent is the only component that runs `zpool` and `zfs`, through
`chroot /host`. The vmd supervisor is separately privileged for QEMU/KVM. The
API itself never needs host access, so Talos stays in charge of the OS and
Naslos stays in charge of the workloads.

## Install

### Desktop installer (recommended)

Download the installer for your platform from
[Naslos-Installer releases](https://github.com/AessemOps/Naslos-Installer/releases).
Boot the target machine from the Talos ISO built from the Naslos schematic,
point the wizard at the node, and it provisions the cluster end to end —
Cilium and local-path storage, the certificate stack, the Helm release, the
first admin, and a TOTP handoff — then writes a recovery ZIP. It creates no
ZFS pool: the first login opens the `/setup` wizard, which plans or imports
storage and walks through folders, people, alerts, remote access, backup and
starter apps. The headless engine is in the same repo if you prefer a CLI. See
the [user manual](docs/user-guide.md#getting-started) for the walkthrough.

### On the Naslos node

```bash
# Once per fresh node: generate the PKI, machine config, and talosconfig
make bootstrap-vm VM_IP=<node-ip>

# Install the chart, its CRDs and prerequisites
make install-vm VM_IP=<node-ip>

# Verify (the domain comes from the values-vm.yaml overlay)
kubectl -n naslos rollout status deploy/naslos-api
DOMAIN=$(sed -n 's/^domain:[[:space:]]*//p' charts/naslos/values-vm.yaml)
curl -sk "https://$DOMAIN/api/health"
```

`VM_IP` has no default. `make install-vm` also needs the
`bootstrap/vm/talosconfig` that `make bootstrap-vm` writes, plus a node already
bootstrapped with that machine config; `bootstrap-vm` prints the
`talosctl apply-config` and `talosctl bootstrap` steps. Then `install-vm`
renders `values.yaml` plus the node overlay `values-vm.yaml` and installs
`crds`, `cert-manager`, and the OVH DNS-01 webhook first. It is a clean install,
not `--reuse-values`. See [docs/deployment.md](docs/deployment.md) for the full
sequence and the required values and credentials.

### Local development

```bash
make all            # build the agent and the UI
make dev-cluster    # boot a single-node Talos dev cluster
kubectl port-forward -n naslos svc/naslos-ui 8080:80
```

## Documentation

The full set lives in [`docs/`](docs/README.md). If you are setting up or
running a node, start with the [user manual](docs/user-guide.md); for the
engineering view, start with the [normative spec](docs/spec.md), then pick a
topic:

| Doc | Topic |
| --- | --- |
| [user-guide](docs/user-guide.md) | User manual: getting started, first setup, everyday use (including Files and My links), replacing a disk, unlocking encrypted datasets, remote access, recovery |
| [architecture](docs/architecture.md) | Design principles, system/deployment/component diagrams, data flows |
| [spec](docs/spec.md) | Normative requirements (FR/SEC/NFR IDs) and contracts |
| [api](docs/api.md) | HTTP API reference for `naslos-api` and `naslos-agent` |
| [bootstrap](docs/bootstrap.md) | Image Factory schematic and the ZFS + NetBird extensions |
| [storage-zfs](docs/storage-zfs.md) | Pools, datasets, zvols, snapshots, storage classes |
| [dataset-encryption](docs/dataset-encryption.md) | Key custody, boot unlock, encrypted send, migration (FR-ENC) |
| [iscsi](docs/iscsi.md) / [nvmeof](docs/nvmeof.md) | iSCSI and NVMe-oF design spikes (go/no-go) |
| [identity-sso](docs/identity-sso.md) | Authelia + OpenLDAP + Samba single sign-on |
| [external-directory](docs/external-directory.md) | Optional external LDAP source (FR-EXT) |
| [rbac-audit](docs/rbac-audit.md) | Role model and append-only audit log |
| [shares](docs/shares.md) / [acl](docs/acl.md) | SMB, NFS, Time Machine, and ACL decisions |
| [files](docs/files.md) | File browser (`naslos-files`), share links, extraction/index pipeline and deployment (FR-FILE/FR-LINK/FR-RAG C2) |
| [search](docs/search.md) | Model connections, per-dataset indexing, permission-checked search and streamed cited Ask (FR-RAG) |
| [easy-mode](docs/easy-mode.md) | Easy mode, the `/setup` first-run wizard, the shared Remote access page / wizard step 7, and composed Folders (transactional create, typed-confirmation delete) |
| [app-catalog](docs/app-catalog.md) | Catalog, schema forms, Helm lifecycle, exposure |
| [datasets-isolation](docs/datasets-isolation.md) | Isolating installed apps from the datasets root |
| [virtual-machines](docs/virtual-machines.md) | QEMU supervisor, networking, console, snapshots |
| [vm-lan-bridge](docs/vm-lan-bridge.md) | VM LAN bridge (FR-VMT-04): design, allow-list, pack member, runbook, owed drill |
| [netbird](docs/netbird.md) | NetBird remote access: spike findings, N1 Talos extension, N2 enrolment API, N3 dashboard/DNS/routes, N4 Private exposure, N5 shared Remote access UI + wizard step, policy, drill plan |
| [buddy-backup](docs/buddy-backup.md) | Owner-to-owner encrypted backup: enrollment, verify, restore |
| [cloud-backup](docs/cloud-backup.md) | S3-compatible encrypted ZFS backup: providers, setup, DR |
| [disaster-recovery](docs/disaster-recovery.md) | Fresh install → config import → pool import → cloud restore, and secret recovery |
| [monitoring](docs/monitoring.md) / [reporting](docs/reporting.md) | Live metrics and bounded history |
| [notifications](docs/notifications.md) | ntfy, webhook, SMTP, and syslog channels |
| [deployment](docs/deployment.md) | Prerequisites, Make targets, Helm values |
| [installer-contract](docs/installer-contract.md) | Install pack format and installer interfaces |
| [operations](docs/operations.md) | Backups, restore, troubleshooting |
| [development](docs/development.md) | Layout, builds, extending the catalog |
| [ui-design-system](docs/ui-design-system.md) | Tokens, shell, shared components, forms/tables, a11y checklist |
| [1.0.0 candidate](docs/1.0.0-candidate.md) | 1.0.0 release notes, validation matrix, drill/soak checklist, schema rollback and operator approvals (pending) |

Audit reports, remediation plans, and archived design notes are indexed at the
end of [`docs/README.md`](docs/README.md).

## Requirements

- [talosctl](https://www.talos.dev/latest/talosctl/installation/) v1.15+
- [kubectl](https://kubernetes.io/docs/tasks/tools/)
- [helm](https://helm.sh/docs/intro/install/)
- [docker](https://docs.docker.com/get-docker/) or [podman](https://podman.io/)
- [rust](https://rustup.rs/) stable (current release) to build the agent, API, vmd, and files broker
- [node](https://nodejs.org/) 20+ to build the UI

## A note on AI-assisted development

Parts of this project were built with AI coding tools. The gates are real
(`cargo fmt/clippy/test`, `npm run check`, `helm lint`, Playwright, and
`scripts/audit.sh` with secret and supply-chain scans), but AI-generated code can
still hide bugs or security issues. Review and test the code before you trust it
with data you cannot lose, and keep backups.

## License

GNU Affero General Public License v3.0; see [LICENSE](LICENSE).
Third-party components and their licenses are listed in [CREDITS.md](CREDITS.md).
