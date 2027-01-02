# AI Handoff — Naslos

**This is the current deployed state plus the operational gotchas, kept
short.** Historical session narratives are in [`docs/archive/`](docs/archive/);
the pre-cleanup handoff snapshot is
[`docs/archive/ai-handoff-log-2026-11-08.md`](docs/archive/ai-handoff-log-2026-11-08.md),
and the shipped-feature narratives, release notes for 0.7.74 and older and the
resolved open items pruned on 2026-12-06 are in
[`docs/archive/ai-handoff-log-2026-12-06.md`](docs/archive/ai-handoff-log-2026-12-06.md).
The 1.0 plan is the local, gitignored
`.kilo/plans/1796477603094-prosumer-1-0-readiness-roadmap.md` (not on GitHub).
Normative requirements are in [`docs/spec.md`](docs/spec.md); build/test/deploy
rules and conventions are in [`AGENTS.md`](AGENTS.md).

## What this is

A single-node NAS appliance on Talos Linux (Kubernetes) with a web UI.

## Production instance (2027-01-02)

- **Hardware:** the production NAS is the bare-metal node `talos-zgr-9yg` at
  `192.168.1.38` (Talos **v1.15.0**, Kubernetes v1.37.0, control-plane Ready).
  The old `192.168.1.117` VM is powered off. The recovery bundle imported into
  `bootstrap/vm/` points at `.38`; the `vm` names (`bootstrap/vm/*`,
  `values-vm.yaml`, `install-vm`, `deploy-vm.sh`) are historical paths for the
  single node, not a VM.
- **Deployed release:** Helm `naslos` chart **`naslos-0.9.2`**, revision 99
  (2027-01-02 01:38 CET, `make install-vm VM_IP=<node-ip>` from `master` after
  the v0.9.2 release), every image digest-pinned by `values-vm.yaml`, every
  current `naslos`/`naslos-privileged` pod Running. Revision 98 ran 0.9.1. The node runs Talos **v1.15.0** (schematic `e9b08940…0c21`:
  `zfs 2.4.5-v1.15.0` + `netbird 0.85.0`, kernel 7.3.10, containerd 2.3.9;
  `machine.install.image` patched to
  `factory.talos.dev/metal-installer/e9b08940…0c21:v1.15.0`). The node was
  upgraded v1.14.7 (old ZFS-only `4dd8…` schematic) → v1.14.9 checkpoint with
  the NetBird schematic → **v1.15.0**, after an etcd snapshot and `volumestatus`
  preflight; the saved legacy machine config validated on 1.15 and had the
  etcd `advertisedSubnets`/`listenSubnets` pins (`192.168.1.0/24`) applied via
  `cluster.etcd`. Revision 97 ran 0.7.90 (Talos v1.14.7/4dd8 at the actual
  pre-upgrade state), 96 ran 0.7.89, 95 ran 0.7.88, 94 ran 0.7.87, and 89 ran
  0.7.80.
- **Live checks (2027-01-02, 0.9.2):** `naslos-openldap-tls` was rotated in the
  same step (new CA, expires 2036-12-30, SAN includes the OpenLDAP service
  FQDN). `/api/files/roots` lists the datasets, so the broker's LDAPS lookup
  works; all 9 running images match the pack digests; `/api/health` 200; full
  live Playwright **156 passed / 0 failed / 179 skipped**. Backup taken first:
  `~/naslos-backups/pre-0.9.2-20270102T001650Z/` (etcd, `/var/lib/naslos`,
  LDAP LDIFs, Secrets, Helm values; sensitive).
- **Owed live drill (FR-VMT-04e, `[OPEN]`): VM LAN bridge.** After 0.10.0 is
  released and deployed (or on a scratch node): create a bridge on a second NIC
  (option A) or VLAN sub-interface (option B), set `virt.lanBridges`, confirm
  `GET /api/virt/capabilities` reports `bridges`/`lanReady: true`, start a Linux
  guest in LAN mode, verify a router DHCP lease for the shown MAC, LAN
  reachability, NAT VMs unaffected, node/UI reachable, missing-bridge `409` and
  no QEMU start, and an explicit mode-switch restart; record evidence in
  `docs/virtual-machines.md` (drill step 11) before clearing `[OPEN]`. Windows 11
  follows once UEFI + Secure Boot + TPM are in the guest image. Never test
  option C (primary uplink) without console access and a maintenance ISO.
- **Open findings from the 0.9.2 deploy (none fixed yet):**
  - **Nightly LDAP backup is broken:** last success 2026-11-23, predates 0.9.2.
    The job gets `Permission denied` writing `/backups/ldap`. It runs as uid
    101, while the directory files belong to uid 100 (gid 101), which is the
    likely cause. Until fixed, take `slapcat` dumps by hand.
  - **Authelia does not restart on a CA rotation:** its pod kept the old CA
    until `naslos-authelia-0` was deleted by hand.
  - **Stale write credential:** the upgrade left the old `service-password` key
    in `naslos-files-ldap`; 0.9.2 no longer uses it, but a fresh install would
    not have it.
  - **Dead control-plane endpoint:** the saved machine config still has
    `cluster.controlPlane.endpoint` on `192.168.1.37`, which causes the
    repeating `k8s.EndpointController` errors.
- **Live drills (2026-12-31, 0.9.1 / Talos v1.15.0):**
  - `talosctl get version` = v1.15.0; `get extensions` = zfs 2.4.5-v1.15.0 +
    netbird 0.85.0 + schematic `e9b08940…0c21`; `get volumestatus` all ready
    (STATE/EPHEMERAL/CRI); K8s node Ready v1.37.0; all platform pods Running;
    `/api/health` 200; `/api/system/version` reports 0.9.1 / Talos v1.15.0 /
    schematic / K8s v1.37.0; `/api/datasets` mounted;
    `/api/remote-access/netbird` reports `enabled: false`, `serviceState: absent`.
  - Full live Playwright: **156 passed / 0 failed / 167 skipped**; the skips
    are mocked-only and environment-conditional specs.
  - Pre-upgrade: etcd snapshot at
    `~/naslos-backups/etcd-pre-0.9.1-20261231T195310Z.db` (44 MB) and
    `machineconfig-pre-0.9.1.yaml`; both upgrades used
    `talosctl upgrade --image factory.talos.dev/metal-installer/e9b08940…0c21:<v>
    --wait=true --drain=false` (the stream resets after reboot; the node came
    back on the target version each time).
- **Live drills (2026-12-06, 0.7.79/0.7.80 — the 1.0 P0 wave):**

  | Drill | Result |
  | --- | --- |
  | Node settings (FR-BUD-22/23/24, D1): `GET`/`PUT /api/system/settings`, seed from the pre-upgrade release, a restart re-resolves the receiver, a live send succeeds | PASS: the upgrade seeded `receiveHostPath` from revision 87's `buddy.*`; `PUT` of a valid dataset brought the receiver up (`/api/buddy/status` 200) and a manual send reached `succeeded`; a restart auto-reconciled from `node-settings.json`; a share-backed dataset got `409` |
  | Disk replace / per-vdev lifecycle (FR-STO-16) on a throwaway file-backed mirror | PASS: `offline`→`online` 200 with a live resilver parsed from `zpool status`; `zpool replace` correctly refused a file vdev as a new disk (`/dev` guard) and a healthy leg without `-f`; the API surfaced each refusal rather than forcing |
  | Locked-dataset preflight (FR-ENC-09): create a share on a locked encrypted dataset, lock a live share, unlock | PASS: create refused with the lock message, the share rendered `locked` and was dropped from `/etc/naslos/shares/smb.conf`, `GET /api/metrics` listed it in `zfs.lockedDatasets` (the banner source), and unlock re-added `[LockedDrill]` automatically within 15 s |
  | Capacity/quota alerts with hysteresis (FR-ALT-10..13): a dataset at 96 % of a 100 K quota | PASS: `alert-policy.json` latched `dataset:Data/naslos-quota-drill: true` and did not re-alert |
  | Self-service account (FR-IDN-19..23): a throwaway user changes its own password, then wrong guesses | PASS: `PUT /api/account/password` 200 with the correct current password (LDAP + SMB synced); 3 wrong guesses then `429` |
  | Full Playwright on 0.7.80 | **135 passed / 2 failed / 29 skipped** (4.6 min); the 2 failures are the self-send specs that need `NASLOS_RECEIVER_URL` (the API pod cannot resolve `naslos.local`) — both pass with `NASLOS_RECEIVER_URL=http://naslos-api.naslos.svc:8080` (9/9 backups specs). PR #337 makes the in-cluster Service the spec default (F2); the 29 skips still count against the 1.0 exit criteria |
  | UI drill fix | a failed `/api/datasets` load blanked the whole Backups page, hiding the fail-closed Receive settings card; fixed and shipped in 0.7.80 |

  **Upgrade finding for the next session:** the 0.7.79 seed copied revision
  87's `receiveHostPath` (`/var/mnt/ssd-storage/naslos-buddy`), but that mount
  is under the `AppsFiles` share, so the new FR-ENC-09/`buddy_store_conflict`
  isolation rule refuses it and the reconciler leaves receive off (503) until an
  admin picks another dataset. The capture is correct (the old Helm path was
  share-backed); the operator just has to re-pick once. Roadmap finding F1 is
  fixed in 0.7.82: Receive settings shows the refusal reason and prompts for
  another dataset instead of silently 503-ing.
- **Release notes (0.7.77 onwards; older ones are in the 2026-12-06 archive
  and the GitHub releases):**
  - `0.10.0` (2027-01-02, **not yet tagged/deployed; branch `feature/vm-lan-bridge`**) — **VM LAN bridge (FR-VMT-04a–d).**
    Opt-in `lan` networking: a guest attaches through `qemu-bridge-helper` to a
    pre-existing Talos `BridgeConfig` host bridge (never created by Naslos or
    vmd), with the stable name-derived MAC on the QEMU device. `virt.lanBridges`
    (default `[]`, empty in both node/installer overlays) is the vmd allow-list;
    non-empty renders the deny-by-default `naslos-vmd-bridge-conf` ConfigMap and
    `VMD_LAN_BRIDGES` plus a pod-local `/dev/net` `emptyDir` for tun `mknod`
    when non-empty (the vmd image asserts `qemu-bridge-helper`; no new host
    mount/privilege, and the empty default probes/mounts neither). `GET /api/virt/capabilities` adds additive `bridges` and
    `lanReady`; API create/update return `422` for invalid `nic`/forwards,
    `409` naming configured bridges when unusable and `503` when capabilities are
    unreachable; the supervisor re-checks the allow-list + bridge link at push
    and start and fails closed (no NAT fallback). UI adds the NAT|LAN selector
    (disabled with the reason when `lanReady` is false), bridge picker, guest
    MAC, port-forward hiding/clearing, mode-switch restart warning and explicit
    isolation warning; list/detail show `LAN via <bridge>` + MAC. The pack
    carries optional `machine-config/vm-lan-bridge.yaml` (options A/B,
    placeholders documented in `docs/installer-contract.md` §1.1.1), never
    applied by default; the base install template is unchanged. Lockstep
    installer `naslos-v0.10.0` required. **Tag/release and production deploy are
    operator-gated; live drill owed (FR-VMT-04e `[OPEN]`).**
  - `0.9.2` (2027-01-01) — **Full-audit remediation (#441–#447).** Fixes the
    findings of the 2027-01-01 audit of 0.9.1: file-broker worker
    cancellation desync and index identity checks, files quiesce/resume pairing
    on every maintenance path, share-link Argon2 concurrency and backoff, AI
    key/consent binding to the connection endpoint, hot-spare path
    normalization, UPS credentials moved to `naslos-keys`, LDAP/SMB password
    rollback, Buddy manifest locking, audit retention at the free-space floor,
    `naslos-files`/`naslos-vmd` in the web-upgrade gates, fail-closed Share
    links settings, `blob:` previews in the CSP, a read-only LDAP bind for the
    broker, and narrower Talos API egress. The chart now **refuses to render**
    when an existing `naslos-openldap-tls` certificate lacks the OpenLDAP
    service FQDN SAN and `files.enabled` is true: rotate that Secret before
    upgrading such a node. Talos and Kubernetes pins are unchanged. **Tagged,
    released and deployed as revision 99**; installer `naslos-v0.9.2` published.
  - `0.9.1` (2026-12-31) — **Talos v1.15.0 upgrade, Kubernetes stays v1.37.0.**
    Moves every Talos pin to v1.15.0 (Dockerfile `talosctl` v1.15.0 with the
    new sha256, pack `talosVersion`, `values-vm.yaml` release facts) with the
    **unchanged** schematic `e9b08940…0c21` (Image Factory now resolves
    `zfs 2.4.5-v1.15.0` + `netbird 0.85.0`). Installer references move to the
    platform path `factory.talos.dev/metal-installer/<schematic>:<version>` in
    `build-install-pack.sh`, the VM patch, the installer template and both Rust
    `talos_installer_image` helpers. Talos 1.15 rejects a legacy `cluster.etcd`
    block alongside its generated `EtcdCAConfig`/`EtcdMemberConfig`, so both
    machine-config patches migrate the LAN subnet pins to an `EtcdMemberConfig`
    document. `make bootstrap-vm` now passes the pack's `--kubernetes-version`
    (v1.37.0) so `gen config` does not default to 1.38.0. talosctl v1.15.0 is
    built with go1.27.5 + x/net v0.64.0, so the talosctl x/net trivy ignores
    are dropped (only kubectl/helm remain). Naslos-Installer must be rebuilt at
    the same version with the v1.15.0 pins (lockstep). **Tagged and released
    `v0.9.1` (pack attached) and deployed to production as Helm revision 98
    with the digest-pinned values-vm overlay**; the dispatched
    Naslos-Installer build published `naslos-v0.9.1`. Production verified as
    above; scratch-VM N-1→N / rollback / fresh-install drills and the 0.9.0
    live feature drills are still owed. Version is 0.9.1 because it carries
    the 0.9.0 wave.
  - `0.9.0` (2026-12-31) — **File browser, share links, model connections and
    per-dataset search + cited Ask (1.0; A1–A3/B1/C1–C3).** The 1.0 wave in one
    release: `naslos-files` broker (A1: new image, chart wiring, LDAP identity
    resolution, worker isolation, dataset visibility, `.naslos/` state and
    quiesce hooks) plus `/api/files/*` operations (A2), the `/files` UI and
    role-filtered navigation (A3), download-only share links (B1: isolated
    `:8081` `/s` listener, hashed tokens/Argon2id passwords, LAN+NetBird
    allowlist, admin-opted-in public `share.<domain>` reach, Settings → Share
    links), AI model connections (C1: OpenAI-compatible providers, write-only
    keys in `naslos-keys`, always-rendered `naslos-api-ai-egress`),
    per-dataset extraction/index (C2: unprivileged extractor sidecar in the
    `naslos-files` image with Tesseract + 9 OCR language packs and Poppler,
    DOCX/XLSX/PPTX/ODF/EPUB parsers, SQLite FTS5 + `sqlite-vec` 0.1.9 index,
    dry scan, provider+dataset cloud consent, monthly token and chunk caps)
    and permission-checked search + streamed cited Ask (C3). Admin routes are
    `/api/ai/*`; user routes are `POST /api/search` and `POST /api/search/ask`
    with the `/search` page. Naslos runs no model runtime: the operator
    supplies cloud API keys or a reachable local Ollama/OpenAI-compatible
    server. The release carries 9 chart images (including `naslos-files`).
    Merged on `master` via PR #435 (release/0.9.0), **tagged and released as
    `v0.9.0`** (2026-12-31) and superseded the same day by `v0.9.1`, which is
    deployed on the production node as Helm revision 98. The 0.9.0/0.9.1 live
    feature drills and the final 1.0.0 candidate soak are still pending; the
    candidate readiness matrix and operator checklist are in
    [docs/1.0.0-candidate.md](docs/1.0.0-candidate.md).
  - `0.8.0` (2026-12-31) — **File browser, share links and model connections
    (1.0; #424–#431).** Prepared the A1–A3/B1/C1 wave: `naslos-files` broker
    and chart wiring, `/api/files/*`, the `/files` UI and role-filtered
    navigation, download-only share links (isolated `:8081` `/s` listener,
    hashed tokens/Argon2id passwords, LAN+NetBird allowlist, admin-opted-in
    public reach) and AI model connections (OpenAI-compatible providers,
    write-only keys in `naslos-keys`, always-rendered
    `naslos-api-ai-egress`). The release branch was merged to `master` but
    never tagged or deployed; it is superseded by `0.9.0`, which adds
    per-dataset indexing/search (C2/C3).
  - `0.7.90` (2026-12-28) — **Easy mode, NetBird remote access and the 1.0
    docs (E1–E6, N1–N6; #387–#419).** Easy mode: per-user Easy/Advanced
    toggle, the `/setup` first-run wizard with the storage planner (consent
    token, per-serial erase consent, import), composed Folders, Easy Home
    health cards and the curated Easy Apps grid with plain-language exposure.
    NetBird: `siderolabs/netbird` Talos extension with the Talos **v1.14.8**
    bump and new schematic (`e9b08940…0c21`, lockstep installer pins) in the
    release pins, admin enrolment API with setup-key Secret custody and guarded
    apply, managed `nas.<domain>` dashboard DNS/routes plus the raw-IP rescue
    path, Private
    app exposure (`local|private|public`; Private is never published
    publicly), and the shared `/remote-access` UI (also wizard step 7) with
    the `cleanupFailed` status field. Also the fresh-install OpenLDAP TLS fix
    (#387), the dependency refresh (#418: base images, `rmcp 3.17.0`,
    `ssh-key 0.7.1`, `jsonschema 0.67`, UI minor/patch), and the E6/N6 docs
    with the new 1.0 user manual (`docs/user-guide.md`, #419). Deployed
    2026-12-30 00:28 CET as Helm revision 97; the node actually remained on
    Talos v1.14.7 with the old ZFS-only `4dd8…` schematic (the v1.14.8/NetBird
    upgrade was not applied then; it was corrected by the 0.9.1 deploy).
  - `0.7.89` (2026-12-13) — **Snapshot holds fix (#378).** On 0.7.88,
    `GET /api/datasets/{name}/snapshots` returned 500 for every dataset with
    snapshots: the agent ran `zfs holds -r <filesystem>` (OpenZFS accepts
    only snapshot operands) and parsed holds in a guessed column order. The
    agent now reads `userrefs` and runs `zfs holds -H <snap>…` only for held
    snapshots (fail closed on an unparseable count); the fixtures use output
    captured on OpenZFS 2.4.4. The lifecycle Playwright spec's ambiguous
    status locator, clone path and leaky cleanup are fixed. Deployed
    2026-12-14 as revision 96 and drilled (see Open items).
  - `0.7.88` (2026-12-13) — **Dataset lifecycle (P0-7, FR-STO-17…20, #374).**
    `PUT /api/datasets/{name}` property edit (allow-list), per-dataset
    snapshots with holds, rollback with typed confirmation, newer-snapshot
    refusal, live-writer guard (`acknowledgeWriters` for enabled shares and
    attached apps), clone and promote (encrypted promote refused). Schedule
    snapshots are now created and tagged atomically. Replication/Buddy bases
    are not rollback-protected (#375). Deployed 2026-12-13 as revision 95;
    the drill found the snapshot panel broken (fixed in 0.7.89).
  - `0.7.87` (2026-12-11) — **SMART scheduler state tracking.** The 0.7.86
    drill found a running long test with no `pending` marker, so every restart
    re-issued it and a manual start could not be refused; the log is now the
    source of truth (a refused start keeps/records the running kind, aborted
    tests finalize instead of going stale, manual start returns 409 when the
    log shows a running test).
  - `0.7.86` (2026-12-11) — **Playwright/a11y fixes from the 0.7.85 run**
    (136 passed / 5 failed / 29 skipped). The DR escrow checkboxes on
    `/backups` had no accessible label (axe `label`); three API tests expected
    400 for an intentionally-404 unknown pool, and the Settings hub locator
    matched the new UPS card too. Fix the labels and the expectations.
  - `0.7.85` (2026-12-11) — **live-drill fixes for the 0.7.82 wave** (also cut
    as 0.7.83/0.7.84; 0.7.83 was abandoned because its release commit kept the
    0.7.82 overlay digests and the pack job caught the mismatch only after the
    mutable `:0.7.83` images were published — the guard now refuses stale
    overlay digests before any image is pushed. 0.7.84 shipped the SMART/KEK
    fixes, and the 0.7.84 DR drill found a third: the receiver rejected the
    `naslos-config` payload kind, so every Buddy DR target failed with
    `unsupported payload kind` (fixed here, with a sender/receiver parity test). Two
    defects the 0.7.82 drills found on the node: `smartctl -j -l selftest`
    nests the ATA table under `ata_smart_self_test_log.standard.table`, so a
    real ATA result never finalized (it sat pending to the 2-hour stale window
    and no failure could alert) — the parser now reads both shapes (#359); and
    the API's `BUDDY_KEK` env was gated on `buddy.enabled`, which the installer
    profile ships false, so Buddy send and the DR config backup failed with
    `no KEK` while receive worked — the env is always wired from the KEK Secret
    (`optional: true`) and `scripts/audit.sh` asserts it renders with
    `buddy.enabled=false` (#359). Docs record the Buddy peer source scope
    (`naslos-dr-config`) a DR target needs.
  - `0.7.82` (2026-12-08) — **the rest of the 1.0 P0 wave.** Hot-spare
    auto-activation (FR-STO-13, D4): the health watcher replaces a two-pass
    FAULTED/UNAVAIL leaf with an AVAIL spare, opt-in per pool in a
    `naslos:spare-autoreplace` ZFS property (new pools on, existing off), never
    during a resilver/scrub, latch written before the destructive replace and
    fail-closed on a newer state file (#341). Scheduled SMART self-tests
    (FR-DHK-07, rewritten): weekly short and monthly long per disk, settings in
    the node-settings store, run/read through the agent, skipped in standby and
    during a scrub/resilver by default, results in Disk health, alerts once on
    failure (#339). Network NUT client (FR-UPS, D2): pure in-tree client,
    settings + credential Secret, polling with on-battery/low-battery/comms-lost
    alerts, a bounded shutdown sequence (graceful VM stop → force → scale apps →
    sync → Talos power-off) that a manual cancel, disabling the client or
    power returning aborts with a real restore of what it stopped, and an
    explicit NUT egress CIDR (#340). Scheduled sealed DR config backups
    (FR-CFG-08): the secret-free export sealed with the cloud/Buddy key
    hierarchy to a cloud destination and/or Buddy peers with retention, restore
    through import dry-run/apply, manual-neutral failure hysteresis, and an
    escrow checklist (#342). Buddy receive now shows the refusal reason when a
    seeded dataset is share-backed instead of silently 503-ing (F1, #340); the
    Playwright self-send specs target the in-cluster Service by default (F2,
    #337); `AI_Handoff.md` pruned with the older narratives archived (F4, #338).
    The node-settings schema is v4 (buddy + smart + ups + dr) and a load-time
    migration offers every event introduced in this release to existing
    notification channels once. **Not yet drilled on the node** (test-only
    build): the storage, SMART, UPS and DR live drills are pending (throwaway
    file-backed pool, NUT `dummy-ups`, fresh-install restore), and Playwright
    on the release is pending.
  - `0.7.80` (2026-12-06) — live-drill fix on top of 0.7.79: a failed
    `/api/datasets` load no longer blanks the whole Backups page, so the
    fail-closed Receive settings card renders with Save disabled instead of
    hiding behind a page-level error (found during the 0.7.79 live drill).
  - `0.7.79` (2026-12-06) — **P0 of the 1.0 roadmap.** API-owned node settings
    (FR-BUD-22/23/24, FR-CFG-07; D1): Buddy receive is enabled and its dataset
    chosen from the UI (`GET|PUT /api/system/settings`), the chart always
    renders the capability, the settings live in
    `/var/lib/naslos/node-settings.json`, and the web upgrader seeds that file
    from the current release before upgrading, so a UI-enabled receiver now
    survives an upgrade (gotcha #20); disk replacement and per-vdev
    lifecycle — replace/offline/online/attach/detach with typed pool-name
    confirmation and live resilver progress (FR-STO-16); capacity, quota,
    scrub-error and job-failure alerts with editable thresholds and hysteresis
    (FR-ALT-10..13); locked-dataset share/app preflight that fails closed with a
    dashboard banner and automatic restore on unlock (FR-ENC-09); self-service
    account page with password change, per-uid backoff, a 2FA link and an
    Authelia SMTP notifier derived from the alert channel (FR-IDN-19..23). Doc
    drift fixed (passphrase keys are implemented, not `[OPEN]`), the Authelia
    wait-for-LDAP init container is chart-managed, and the 1.0 exit criteria
    are in the spec VER section.
  - `0.7.77` (2026-12-04) — **Talos v1.14.7** install target (talosctl pin,
    Image Factory installer/ISO and the web-upgrader target; the node is
    upgraded from the UI in this release); the open Dependabot dependency
    groups land (UI minor/patch incl. `svelte` 5.59 and `vite` 8.4, Rust
    `rmcp` 3.12 and `jsonschema` 0.63, Debian/Node base-image refreshes); the
    Authelia session-expiry redirect to the portal (#313); the alpine runtime
    stages run `apk upgrade` so busybox/openssl/musl security rebuilds clear
    the Trivy gate; a vmd test helper now reports the start error instead of a
    bare timeout.
- **Storage:** `Data` (10.9T, `sdc` + `sdb` cache) is ONLINE with datasets under
  `/var/mnt/Data` (normalized from the old TrueNAS `/Data` tree); `ssd-storage`
  (238G, `nvme0n1`) hosts app data. Ownership is `admin:naslos_users`
  (10001:10000), directories setgid. The `naslos-pool-ssd-storage-*`
  provisioner/StorageClass remains from the storage-pool drill.
- **Apps/domains:** `searxng` (`naslos-app-1`, `search.shail.ovh`; 57-result
  live test, `searxng-internet`), `audiobookshelf` (`naslos-app-2`,
  `audio.shail.ovh`, `audiobooks`), `calibre-web` (`naslos-app-3`,
  `calibre.shail.ovh`, `ebooks`), `jellyfin` (`naslos-app-4`, `jelly.shail.ovh`,
  `animes`/`movies`/`series`/`ukrmovies`, wizard complete), `radarr`
  (`naslos-app-5`, `radarr.shail.ovh`, `movies`/`ukrmovies`), `sonarr`
  (`naslos-app-6`, `sonarr.shail.ovh`, `animes`/`series`), `flaresolverr`
  (`naslos-app-7`, `http://flaresolverr.naslos.local`, internal), `bazarr`
  (`naslos-app-8`, `https://bazarr.shail.ovh`,
  `animes`/`movies`/`series`/`ukrmovies`), `seerr` (`naslos-app-9`,
  `https://serve.shail.ovh`), `prowlarr` (`naslos-app-p2`,
  `https://prowlarr.shail.ovh`, privileged), and `qbittorrent`
  (`naslos-app-p1`, `https://qbit.shail.ovh`, privileged,
  `animes`/`downloads`/`movies`/`series`/`ukrmovies`). Every dataset app runs
  as `10001:10000` (PGID `naslos_users`); the LinuxServer apps needed a one-off
  `chown -R 10001:10000 /config` after the UID/GID switch. Datasets under
  `/var/mnt/Data` are recursively group-owned `naslos_users` (10000). The
  `shail.ovh` domain (OVH, production, `sso: true`) and
  `naslos-shail-ovh-tls` are present. The baseline pool has **32 provisioned
  slots with a usable limit of 20** (`GET /api/apps/namespaces`: 9 used, 11
  available); the privileged pool has 2 used of 4, `naslos-app-p3..p4` free.
- **Latest release:** `v0.9.2` (2027-01-02), deployed to production as Helm
  revision 99; installer `naslos-v0.9.2` published. Pack digests (pinned in
  `values-vm.yaml`): api `a349e224…`, agent `c8d56252…`, ui `1b3af828…`, samba
  `1005b4a9…`, nfs `2cdfc31e…`, terminal `54830186…`, vmd `b67e5829…`, files
  `fa427455…`, openldap `a6cf37ff…`.
- **Previous release:** `v0.9.1` (2026-12-31), Helm revision 98. It
  carries the 0.9.0 wave (file browser, share links, model connections,
  per-dataset search + cited Ask) plus the **Talos v1.15.0** upgrade
  (schematic `e9b08940…0c21`, `zfs 2.4.5-v1.15.0` + `netbird 0.85.0`,
  Kubernetes stays v1.37.0, installer image `metal-installer`). Published
  release pack digests (pinned in `values-vm.yaml`): api `8c63cb4d…`, agent
  `a52e8d72…`, ui `2645271a…`, samba `a72bac1c…`, nfs `66ec04cc…`, terminal
  `4aa8695b…`, vmd `8e17932a…`, files `87c8ff94…`, openldap `1edb5cdb…`.
  The dispatched installer build published `naslos-v0.9.1`.
  Prior revision 97 ran 0.7.90 on Talos v1.14.7 with the old ZFS-only `4dd8…`
  schematic (the earlier handoff's v1.14.8/e9b claim was not the actual node
  state); revision 96 ran 0.7.89 (digests api `c1fa02ac…`, ui `301d59bb…`,
  agent `a02d01a7…`, vmd `de9af7ce…`, samba `076cfb95…`, nfs `6359aaa4…`,
  terminal `e1489ddb…`, openldap `75053b0b…`), 95 ran 0.7.88 and 94 ran
  0.7.87. Packs are attached for each tag and the node overlay digests are
  pinned. `v0.7.82` (2026-12-10) was the 1.0 P0-wave release; `0.7.83` was
  abandoned (a stale overlay digest was caught only after `:0.7.83` images
  published — the guard now refuses that before pushing).

### File browser, share links, model connections and search (0.9.0/0.9.1 — released and deployed)

The 1.0 wave is released and deployed: `v0.9.0` was tagged and released on
2026-12-31, `v0.9.1` added Talos v1.15.0, and `v0.9.2` (audit fixes) is
deployed on the production node as Helm revision 99 with the digest-pinned `values-vm.yaml`
overlay (Talos v1.15.0, Kubernetes v1.37.0); `naslos-v0.9.2` was published by
the dispatched installer build. `rust/files/` + `rust/identity/` and the
`naslos-files` image/chart wiring
(9th chart image, digest maps, audit and pack updated) with LDAP identity
resolution, worker isolation, dataset visibility, `.naslos/` state and the
quiesce hooks (A1); the `/api/files/*` operations and `/files` UI with
role-filtered navigation (A2/A3); download-only share links on the isolated
`:8081` `/s` listener with admin-owned settings and opt-in public reach (B1);
AI model connections with write-only `naslos-keys` Secrets and the
always-rendered `naslos-api-ai-egress` policy (C1); per-dataset extraction and
indexing in the `naslos-files` extractor sidecar (Tesseract + 9 OCR language
packs, Poppler, Office/EPUB parsers, SQLite FTS5 + `sqlite-vec` 0.1.9, dry scan,
provider+dataset cloud consent, monthly token and chunk caps) (C2); and
permission-checked `POST /api/search` plus streamed cited `POST /api/search/ask`
with the `/search` page (C3). Naslos runs no model runtime: the operator
supplies either cloud API keys or a reachable local Ollama/OpenAI-compatible
server, and indexing/search stay off until an admin configures them. The
`ghcr.io/aessemops/naslos-files` package is public with the other chart
packages (9 total) and the install pack is attached to the release.

Still owed before 1.0: the 0.9.0/0.9.1 live feature drills, the scratch-VM
installer-profile N-1→N web-upgrade/rollback/fresh-install drills,
and the final 1.0.0 candidate 7-day soak. Those gates and the operator
checklist are in [docs/1.0.0-candidate.md](docs/1.0.0-candidate.md). See
[docs/files.md](docs/files.md), [docs/search.md](docs/search.md) and
[docs/deployment.md](docs/deployment.md).

### Open items

- **Follow-up release — Kubernetes 1.38.0 + Cilium 1.21 (gated on Cilium
  1.21.0 GA):** only `v1.21.0-pre.*` exists (latest `pre.5`, 2026-12-03);
  latest stable is 1.20.6 and Cilium 1.20 is not proven on K8s 1.38. When GA
  exists: pin `KUBERNETES_VERSION=v1.38.0`, `kubectl v1.38.x` + sha256, keep
  talosctl v1.15.x, regenerate `bootstrap/cilium/cilium.yaml` with the pinned
  generator args and re-run `render-cilium.sh`/`render-installer-template.sh`,
  update audit/docs/CREDITS. **Existing nodes keep the Cilium inline manifest
  in their saved machine config** (`KubeInlineManifestConfig`), so the new
  manifest must be applied with `talosctl apply-config --mode=no-reboot` (or
  equivalent) before `talosctl upgrade-k8s --to v1.38.0`; `upgrade-k8s` has no
  automatic rollback — dry-run first and take an etcd snapshot.
- **0.9.1 / Talos 1.15.0 follow-ups:** production rollout and verification are
  **done** (see production instance). The `naslos-v0.9.1` installer release
  was rebuilt from the PR-66 merge commit (`640a782`) and its tag moved to it,
  so the macOS bundles are ad-hoc signed and the `.app.tar.gz` restores
  executable bits (verified `_CodeSignature/CodeResources` and `755` modes).
  Still owed: scratch-VM N-1→N web-upgrade, rollback, and fresh-install drills
  from the 0.9.1 pack, and the 0.9.0/0.9.1 live feature drills and soak.
- **1.0 roadmap (P0):** items 1, 2, 4, 8 and 9 shipped in 0.7.79; items 3
  (FR-STO-13), 5 (FR-DHK-07), 6 (FR-UPS) and 10 (FR-CFG-08) shipped in 0.7.82
  and were drilled on 2026-12-12. Item 7 (dataset lifecycle, FR-STO-17…20)
  shipped in 0.7.88 (#374), with the holds fix in 0.7.89 (#378); drilled on
  0.7.89. **All 10 P0 items have shipped.** The **7-day soak started with the
  0.7.89 deploy (2026-12-14 08:02Z, revision 96), restarted with the 0.7.90
  deploy (2026-12-30 00:28 CET, revision 97); the 0.9.1 deploy (2026-12-31,
  revision 98) and the 0.9.2 deploy (2027-01-02, revision 99) followed, and the soak must be restarted on the final 1.0.0
  candidate**.
- **Drill results (2026-12-30, node 0.7.90, revision 97, Talos v1.14.7):**
  live Playwright **156 passed / 0 failed / 128 skipped** (mocked-only and
  environment-conditional specs skipped); `/api/health` 200 and the UI 302 to
  Authelia; `/api/system/version` reported 0.7.90 / Talos v1.14.7 / schematic
  `4dd8…`. The node then ran Talos v1.14.7 with the old ZFS-only `4dd8…`
  schematic (the earlier note claiming v1.14.8/`e9b…` was not the actual node
  state); the 2026-12-31 0.9.1 deploy moved it to v1.15.0. **Feature drills
  for E/N and the 0.9.0/0.9.1 wave on this node are still owed.**
- **Drill results (2026-12-14, node 0.7.89, revision 96):**
  - Playwright: **144 passed / 0 failed / 29 skipped**;
    `dataset-lifecycle.spec.ts` passed 4/4 (it includes the auth setup).
  - Live API drill on a throwaway `<pool>/e2e-drill89` dataset, all passing:
    - property edit: an unknown key and an injected value each return 400;
      `compression`/`quota` applied (checked with `zfs get`);
    - the snapshot list reports used/referenced bytes, holds and schedule
      ownership;
    - rollback:
      - a wrong `confirm` returns 400;
      - a rollback past newer snapshots is refused with 409 and the newer
        snapshots are listed;
      - a schedule-owned newer snapshot is refused with 409 even with
        `destroyNewer`;
      - an unprotected newer snapshot is destroyed with `destroyNewer`;
    - clone:
      - clone onto the source returns 400;
      - a clone is created;
      - destroying a snapshot that has a clone returns 409;
    - promote:
      - promoting a non-clone returns 409;
      - promoting a clone moves the origin;
    - every route writes begin and end audit records, and
      `/api/audit/verify` reports no errors.
  - Not drilled live: the `acknowledgeWriters` share/app guard and the
    encrypted-promote refusal, which are covered by route tests.
  - Clean-up: no `e2e-` datasets remain.
- **Drill results (2026-12-13, node 0.7.88, revision 95):** Playwright
  **142 passed / 2 failed / 29 skipped**. Both failures are in
  `dataset-lifecycle.spec.ts`: the snapshot list returned 500 (`zfs holds -r`
  on a filesystem), plus spec defects. Each failed run leaked a
  `<pool>/e2e-rb-*` dataset, removed by hand. The other lifecycle tests
  (property validation) and the rest of the suite pass. All fixed in 0.7.89.
- **Drill results (2026-12-12, node 0.7.87):** spare auto-activation — flag
  GET/PUT and the pool property work, and a file-backed mirror UNAVAIL leaf
  with an AVAIL spare was detected on the second pass and attempted once (a
  `failed` latch, one audit entry, no retry storm); the replace was refused
  because a file spare is not a `/dev` whole disk (the agent guard), so a
  **real-disk** activation is still unproven (no free disk). SMART — standby
  skip and the override work; an NVMe short test finalized `passed:true` with
  its hours; a scheduler-started long test on an ATA disk is tracked across
  restarts and a manual start returns 409 while it runs (four defects found and
  fixed: ATA `standard.table` parse, KEK env gating, lost pending state,
  aborted-result finalize). UPS — settings/validation/test-connection and
  comms-loss safety (no shutdown on an unreachable server, `connected:false`)
  work; a **full NUT protocol drill is blocked** — no NUT host, and a
  hostNetwork responder is unreachable from pods (Talos host firewall). DR —
  a manual sealed backup to a Buddy target succeeds, lists, and restores as a
  dry run (two defects fixed: peer source scope `naslos-dr-config` documented,
  receiver payload kind). Playwright — **141 passed / 0 failed / 29 skipped**
  on 0.7.86 and again on 0.7.87; the 29 skips are the pre-existing
  environment-conditional specs.
- **Accepted 1.0 limitation (F3):** the API's fixed RW `/pools` mount carries
  share group 10000, so the API can write every share dataset
  (docs/buddy-backup.md). List it as a known limitation in the 1.0 release
  notes.
- **1.0 exit-criteria drills still open:** an N-1→N web upgrade on an
  **installer-profile** node (the production node is `values-vm`, so this needs
  a scratch install), the 0.9.0/0.9.1 live feature drills and scratch
  N-1→N / rollback / fresh-install drills from the 0.9.2 pack, and a 7-day soak
  restarted on the final 1.0.0 candidate. `v0.9.0` to `v0.9.2` are
  tagged/published and `v0.9.2` is deployed (Helm revision 99, Talos v1.15.0,
  Kubernetes v1.37.0); the remaining 0.9.0→1.0.0 candidate gates and operator
  approvals are tracked in [docs/1.0.0-candidate.md](docs/1.0.0-candidate.md).
- **Scratch VM (2026-12-18):** a local QEMU/libvirt guest `naslos-scratch`
  (4 vCPU / 8 GiB, 40 GiB OS disk plus three empty 20 GiB data disks for ZFS
  drills), installed with the headless installer engine from the 0.7.89 pack
  (installer profile). Its talosconfig, kubeconfig, recovery ZIP and admin
  credentials stay on the operator workstation, never in the repo.
- **Fresh-install hang (0.7.1–0.7.89, fixed in #387):** a missing `---` in
  `openldap-secrets.yaml` meant a fresh install never created
  `naslos-openldap-tls`, so OpenLDAP, the API and the LDAP bootstrap hook hung
  on the mount and the Helm install timed out. Existing nodes are unaffected
  (upgrades re-emit the existing Secret). On the scratch VM the Secret was
  hand-created from the release manifest (CA verified identical to
  `naslos-openldap-ca`) and the install resumed. **Owed:** a patch release
  carrying the fix plus a lockstep `naslos-vX.Y.Z` installer, then a clean
  re-install of the scratch VM from that pack (the fresh-install exit drill).
- **Merged on `master` since 0.7.89 (released in 0.7.90, deployed 2026-12-30
  as revision 97):** everything below is on `master`, in the 0.7.90 release
  and now on the node.
  - #391 — api/terminal images on alpine 3.25.1, kubectl v1.37.4, helm
    v4.3.3; `.trivyignore.yaml` keeps only path-scoped Go-toolchain/x-net
    ignores for the vendored CLIs (expire 2027-01-31; the talosctl Go-stdlib
    entries were dropped in #397, and its x/net entries were dropped in 0.9.1
    once talosctl moved to v1.15.0 built with go1.27.5 + x/net v0.64.0,
    leaving only kubectl/helm). Merged at 13:38Z while the re-run Kilo Code
    Review was in flight; Kilo then passed the merged head `1c29172` (no
    issues).
  - #387 — the fresh-install fix above.
  - #388 — Easy mode core (E1, FR-EASY-01…04): `setup` section in node
    settings (fail-safe seed: an unreadable pool root or unreachable agent
    keeps the node completed/Advanced), `GET|PUT /api/account/preferences`,
    `GET /api/setup/state`, `PUT /api/setup/steps/{step}`,
    `POST /api/setup/complete`, `POST /api/setup/rerun`, the Easy shell and
    the `/setup` placeholder.
  - #390 — NetBird spike (N0): `docs/netbird.md` with findings, N1–N5
    implications and a scratch-VM drill plan. Items 4 (hostPort 443 over
    `wt0`) and 5 (Talos API/dashboard over NetBird) were unverified at merge;
    the 2026-12-27 scratch drill partially verified them (see
    `docs/netbird.md` "Scratch VM live drill results"). Item 3 is refuted: the web upgrader will not move a
    node to a new schematic at the same Talos version, so N1 pairs the
    NetBird schematic (`e9b08940…0c21`) with a Talos v1.14.8 bump.
  - #392 — Easy Home and Easy Apps (E5, FR-EASY-20…22): Home cards (storage,
    last backup, remote access, updates incl. a blocked-reason state,
    alerts), the curated Easy Apps grid and the Easy app install dialog with Local/Private/Public exposure (Private only once N4 reports
    support; never defaults to Public; TLS and auth both off locks to Local).
  - #393 — Easy Folders (E4, FR-EASY-05…08): `GET|POST /api/folders`,
    `DELETE /api/folders/{name}`; transactional create (dataset, root
    ownership via a new agent `dataset-owner` step, SMB share, ACL, optional
    Keep-versions schedule) with GUID-bound rollback, and delete with a
    generation check before any restore.
  - #397 — NetBird schematic (N1): `siderolabs/netbird` added to the
    schematic (`e9b08940…0c21`, factory-verified; inert until configured) and
    Talos/talosctl v1.14.7 → **v1.14.8** across every pin. The talosctl
    Go-stdlib trivy ignores are dropped; only its x/net ignores
    (CVE-2026-97044/97047) remain. **Release lockstep:** the
    `Naslos-Installer` fallback pins (`cmd/naslos-install/main.go`,
    `Makefile`, `scripts/build-sidecar.sh`, `desktop/ui/src/lib/steps.ts`
    and their test fixtures) must be refreshed in the same-version installer
    release (see the PR body). The live boot check (`netbird` listed by
    `talosctl get extensions`) was confirmed on the scratch VM on 2026-12-27
    (upgrade from v1.14.7 to the v1.14.8 schematic, `netbird 0.82.0`; enrolled
    on `wt0`, key removed by document replacement and persisted across a
    reboot; Traefik `:443` and the Talos API `:50000` answer on the overlay
    IP from the node). See `docs/netbird.md` "Scratch VM live drill results".
    **Still open (peer path):** a second NetBird peer for the source IP
    Traefik sees, the policy check, the negative re-enrolment-without-key and
    dashboard peer-deletion checks, the overlay certSAN, and API resilience
    with Traefik/kube-apiserver stopped.
  - #389 — Storage planner (E2, FR-SETUP-01…07): read-only
    `POST /api/setup/plan`, consent-token-bound `POST /api/setup/apply` (erase
    consent by serial, typed `start fresh`, import, optional SMART drive
    check) with `GET /api/setup/jobs[/{id}]` progress; agent strict pool
    listing (`GET /api/v1/pools?strict=true`, 502 with a sanitised reason).
    The agent's zpool member resolver uses one probe-first, fail-closed
    algorithm (strict kernel grammar, every `/dev/disk/*` scheme, literal
    ambiguity refusal, skips only after resolution fails). Parser tests use
    real OpenZFS 2.4.4 output captured on the scratch VM. **Apply has not yet
    been drilled on the scratch VM** (wizard drill pending E3).
  - #400 — Dependency refresh superseding Dependabot #381/#382/#384/#395/#396
    (closed): jsonschema 0.65, object_store 0.14.3, rmcp 3.16.0 (license
    corrected to Apache-2.0), rustls 0.23.49 with the API's TLS builders moved
    to `builder_with_provider` through a shared `rustls_crypto_provider()`
    helper (ring), UI minor/patch bumps, node 24.24.0 base image, a new
    `dtolnay/rust-toolchain` pin, and a CREDITS refresh (including the
    Actions rows). It also carries the gitleaks history allowlist for the fake
    NetBird fixture placeholder `OLDKEY-12345` (the history scan covers all
    refs).
  - #399 — NetBird enrolment API (N2, FR-NB-01…08): admin audited
    `GET|PUT|DELETE /api/remote-access/netbird`; guarded `--mode=try` apply
    under one shared node-config lock with FR-NET, setup key only in the
    `naslos-netbird-setup` Secret (never in responses, logs, audit or argv;
    volatile wipe and zero-filled temp files), document replacement drops the
    key after enrolment, bounded backoff with a terminal Failed state and a
    `remote_access_cleanup_failed` alert, and `remote_access_lost`/`restored`
    events. The Talos side was drilled on the scratch VM on 2026-12-27; the
    API itself has not been drilled end to end yet.
  - #402 — Setup wizard (E3, FR-EASY-10…15): `/setup` runs the ten steps
    (welcome/health, server basics with display name + IANA-shaped timezone,
    storage via the E2 planner with per-serial erase consent and `start fresh`,
    folders, people, alerts, a skippable Remote access placeholder (replaced by the shared flow in #408), backup
    guidance, starter-pack apps filtered by the live catalog, finish). Steps
    after Storage are skippable and resumable; node settings schema is v7
    (adds `server`; keeps N2's `remoteAccess`).
  - #404 — Admin dashboard over NetBird (N3, FR-NB-09…12): publishes
    `nas.<domain>` A → NetBird IP through OVH/Cloudflare (ownership/adoption per
    FR-DNS-09, identity snapshot + `pendingCleanup` retries, safe-filtered
    provider config), renders the `nas.<domain>` routes and the raw-IP rescue
    route with LAN+NetBird `ipAllowList` (chart CIDRs scalar-or-list, incl.
    `nodeCIDR`), wires admin two-factor Authelia rules ahead of wildcard
    one-factor rules and an exact raw-IP cookie/rule, pins etcd/kubelet to the
    LAN subnet in the VM/installer profiles. **Not yet drilled live** (N3 is
    unit/helm-tested only).
  - #407 — Private app exposure (N4, FR-NB-13…16): `exposure.level:
    local|private|public` with legacy `localOnly` migration; Private keeps the
    LAN host and adds `<app>.<domain>` A → connected NetBird IPv4 (OVH/Cloudflare
    only, never a public record, ownership/adoption/`pendingCleanup` per
    FR-DNS-09) plus per-host `<name>`/`<name>.private` IngressRoutes with
    per-domain TLS/forwardAuth and `[LAN, NetBird]` allowlists; host uniqueness
    incl. the Private host; remote-reconcile hook on connect/disconnect/IP/domain
    change; Easy Private seam enabled; `scripts/audit.sh` private-exposure
    no-public-record guard. **Not yet drilled live** (unit/routing/UI-tested only).
  - #408 — Remote access UI (N5, FR-NB-17; FR-EASY-04/10/20): admin-only
    `/remote-access` page backed by the shared `RemoteAccessFlow` component,
    reused as setup wizard step 7 (skippable/resumable). Guided flow: NetBird
    account, one-off setup key with group `naslos` and recommended policy
    (never `All`; TCP 443, optional admin TCP 50000), password-type key cleared
    and never echoed, optional https-only management URL with explicit
    private-network opt-in, immediate Connect with bounded polling (no reboot),
    status/IP/dashboard/raw-IP rescue/Talos `:50000`, error fields plus
    `setupKeyPending` and the new `cleanupFailed` status field, confirmed
    Disconnect/Clear cleanup with server-side peer-removal caveat, add
    phone/laptop steps and D8 no-managed-domain caveat. Advanced exposure form
    now uses the Easy labels and gates Private on capability, connected Remote
    access, managed domain and TLS (falls back to Local when TLS is off).
    **Not yet drilled live** (unit/UI/mocked-tested only).
  - #418 — Dependency refresh superseding Dependabot #409–#417 (closed):
    Debian/Rust base-image digests, UI minor/patch (`@sveltejs/adapter-static`
    4.0.2, `@sveltejs/vite-plugin-svelte` 7.4.0), Rust group (`rmcp 3.17.0`,
    `ssh-key 0.7.1`, `libc`/`thiserror`/`tokio`), `jsonschema 0.67`;
    `CREDITS.md` rows/notes refreshed; no code adaptations needed.
  - #419 — E6/N6 docs and the 1.0 user manual: adds `docs/user-guide.md`
    (installer, first login, `/setup` wizard, Easy/Advanced, everyday use, disk
    replacement, unlock after reboot, NetBird remote access, recovery/DR) linked
    from `docs/README.md` and the README; reconciles the spec/README/
    installer-contract/netbird/easy-mode/deployment/disaster-recovery/operations docs;
    clarifies Finish is not skippable (FR-EASY-10/14) with a mocked
    Finish-no-Skip assertion.
- **E/N delivery:** E1–E6 and N1–N6 are all merged on `master` (final docs and
  the user manual in #419); no open E/N PRs. The 1.0 release cut, the remaining
  live drills and the 7-day soak on the final candidate are still owed (see the
  roadmap).
- **OpenLDAP `command` override:** the StatefulSet still carries the old
  temporary `ulimit -Sn 8192` command override (the permanent cap is in the
  0.7.65 image). Helm's three-way merge keeps the live-only field; it is
  harmless, and the roadmap's release hygiene clears it through a managed
  field.
- **Legacy shared-namespace apps** still hold the wildcard TLS Secret; move
  them to per-app namespaces (release hygiene).

- **`ssh-key` 0.7 stable (pinned to `=0.7.1`; moved off the RC in 0.7.87):**
  0.7.1 carries the Unix private-key permission fix and requires
  `ssh-encoding` >= 0.4.2 (lock: 0.4.3); the pin still clears
  RUSTSEC-2026-0620 (`curve25519-dalek` 5.1.0). `rust/api/tests/buddy_interop.rs`
  proves OpenSSH compatibility against `ssh-keygen` and a 0.6-written Buddy
  identity (docs/buddy-backup.md §2).
  `rustls` 0.23.48 deprecates `crypto::ring::default_provider` (no post-quantum
  key exchange); the API/vmd provider installs are marked `#[allow(deprecated)]`
  deliberately (local TLS, ring still the installed provider). Moving those to
  `aws_lc_rs` is a follow-up, not a 0.7.87 change.
- **Design only, not implemented:** GPU support (`docs/gpu.md`, Intel/AMD and
  NVIDIA; needs a new Talos schematic and a lockstep installer release) and the
  VM LAN bridge (`docs/vm-lan-bridge.md`, FR-VMT-04; lockout risk on the
  single-NIC node).
- **Encrypted replication (released in 0.7.64; live drill pending):**
  FR-ENC-07. An encrypted source is sent raw
  (`zfs send -w`) into a destination the job creates (its parent must exist);
  the job creates the source key Secret for the destination (create-only; a
  matching leftover is reused) and the agent loads it before the mount, so the
  replica mounts immediately and is locked after a reboot until the normal
  unlock. A full send into an existing encrypted replica, a mixed-chain pair, a
  key mismatch, a multi-root recursive send and a recursive send over an
  encrypted descendant (filesystem or zvol) in a plain tree are refused. OpenZFS refuses `zfs receive -F` for encrypted datasets, which is
  why the first send must target a new name. The drill on a deployed build must
  confirm: create an encrypted dataset → replicate to a new name → replica is
  `keystatus=available` and mounted → rerun sends an incremental → reboot leaves
  it locked until unlock.
- **Replication + zvol UI (released in 0.7.64; live drill pending):** the
  `/replication` page (create from two existing datasets,
  live progress, cancel, history with the terminal result) and the Block volumes
  (zvols) section on the pool page (create, grow, typed-name destroy) now front
  the existing FR-REP and FR-ZVOL APIs. Covered by
  `ui/tests/replication.spec.ts` and `ui/tests/zvols.spec.ts`, and `/replication`
  is in the a11y route scan.
- **Baseline namespace pool:** 20 usable of 32 provisioned slots after the
  2026-11-10 release. The limit is owner-editable in **Apps → Installed**
  (`PUT /api/apps/namespaces`); a limit above the provisioned count still needs
  a chart change (`apps.isolation.namespaces`) and a platform upgrade.
  Privileged apps still have `naslos-app-p2..p4`.
- **Multi-dataset live drill:** six apps now mount datasets (Jellyfin and Sonarr
  have several), which exercises the per-dataset claims and
  `/datasets/<name>` mounts. Still to verify: remove one dataset from an
  installed app and confirm its claim and registry attachment are cleaned up,
  and attach a second dataset to an existing app.
- **SSO portal:** verified live after 0.3.13 — `https://shail.ovh/authelia/`
  returns the Authelia page and `radarr.shail.ovh`/`sonarr.shail.ovh` redirect
  there (`rd` back to the app). Log in and confirm the full forwardAuth round
  trip.

## How to operate

```bash
# Gates (run inside the repo; there is no make test/lint)
cd rust && cargo fmt --all -- --check
cd rust && cargo clippy -p naslos-api --all-targets -- -D warnings
cd rust && cargo test -p naslos-api
cd rust && cargo test -p naslos-agent
cd rust && cargo test -p naslos-vmd
cd ui   && npm run check && npm run build
helm lint charts/naslos -f charts/naslos/values.yaml -f charts/naslos/values-vm.yaml
helm lint charts/naslos -f charts/naslos/values.yaml -f charts/naslos/values-installer.yaml
sh scripts/audit.sh
```

- **Deploy:** `make install-vm` is the historical target name for the single
  node. It renders `-f values.yaml -f values-vm.yaml` (not `--reuse-values`),
  installs `crds`, `cert-manager` and the OVH webhook first, and targets the
  current kubeconfig (`bootstrap/vm/kubeconfig`, endpoint `192.168.1.38`).
  Always bump image tags; the registry reuses tags and the chart pulls with
  `IfNotPresent`.
- **Verify:** `kubectl -n naslos rollout status deploy/naslos-api` and
  `curl -sk https://naslos.local/api/health` (`naslos.local` resolves to
  `192.168.1.38`).
- **Cluster access:** `export KUBECONFIG=bootstrap/vm/kubeconfig` and
  `export TALOSCONFIG=bootstrap/vm/talosconfig` (the files point at `.38`).
- **API access:** the API is owner-gated and restricted to the proxy/pod CIDR.
  Query it from a trusted pod (e.g.
  `kubectl -n naslos-privileged exec deploy/naslos-terminal`) with
  `Remote-User`, `Remote-Groups` and `X-Naslos-Proxy-Secret`, not from the
  workstation.

## Operational gotchas (hard-won — read before drilling)

1. **Always bump image tag suffixes.** The registry reuses tags and the chart
   pulls with `IfNotPresent`, so a retag alone can keep running old code
   (NAS-022). Digests are supported (`api.image.digest`, `make image-digests`);
   a stored digest wins over a new tag until you clear it
   (`--set api.image.digest=`).
2. **`helm upgrade --reuse-values` ignores `-f` files.** Anything new must be
   passed with `--set` (e.g. `ingress.enabled`), or the release keeps old values
   and templates that dereference new keys can fail to render.
3. **There is one posture and it is authenticated.** Traefik on hostPort 80/443
   with Authelia forwardAuth; no NodePort and no auth bypass exist. `make
   install-vm` installs it; there is no unauthenticated listener to fall back to
   (NAS-008 resolved).
4. **The buddy identity is the KEK.** `/var/lib/naslos/buddy-identity.json` holds
   the private key and the key-encryption key: losing it makes every stored
   backup unreadable, and `helm uninstall` would delete it (CR-02). Back it up
   separately.
5. **Platform mount-propagation trap (root cause found and fixed
   2026-11-20).** The agent runs zfs via `chroot /host`, and its host-root
   bind was `HostToContainer` — so every dataset created through the agent
   mounted only in the agent pod's namespace: the host saw a plain directory
   on the parent, shares of new datasets served pool-root bytes instead of
   the dataset (violating FR-SHR-01), and vmd's `wait_for_dir` timed out
   after 60 s on every VM create. The chart now declares the agent's
   host-root bind **Bidirectional**, so chroot-created mounts propagate up
   to the host and on to every HostToContainer consumer. Datasets created
   while a pre-fix agent ran (anything created after the last host mount
   event, not just VM datasets) still need one convergence: run `zfs mount
   -a` on the host (a privileged nsenter one-shot) or reboot. `zfs send`
   guards (`requireMountedDataset`, UsedBytes) remain in place for any
   dataset still mounted pod-side.
6. **The receive dataset's ownership is fixed by the
   `fix-receive-dataset-ownership` init container** (uid 65532). Manual
   fallback: `chown 65532:65532 /var/mnt/<pool>/naslos-buddy`.
7. **Store-root dot files matter:** `.enroll-used` records a spent enrollment
   token (delete it to re-arm the token), `.nonces` is the persisted replay
   cache. Both are dot-prefixed so quota accounting ignores them; wiping `k*`
   directories clears the stored backups.
8. **Quotas are per key and count *sealed* bytes**, and `MinPeerQuota` is one
   sealed chunk (`MaxSealedChunkSize`), not one plain chunk.
9. **The Playwright suite runs against the live node and can skip** when the
   identity, a dataset or a peer scope is missing: treat a skip as a setup gap,
   not a pass (CR-23). It authenticates through Authelia (credentials in the
   gitignored `ui/.env.playwright.local`) and runs against
   `https://naslos.local`.
10. **A dataset once mounted in a pod namespace can answer `dataset is busy`.**
    `zfs receive` runs through the privileged agent, so the destination stays
    mounted in the **agent's** mount namespace (the terminal pod's namespace
    does not see that mount). `DestroyDataset` now recovers on its own: on a
    busy failure it forces `zfs unmount -f`, then clears
    `mountpoint=none,canmount=off` and retries. Only a residual leaked-kernel
    reference (no mounts, no holds, no snapshots) still needs a pool
    export/import, which the agent deliberately does not do; the error names
    that state. `kubectl -n naslos-privileged rollout restart ds/naslos-agent`
    remains a manual fallback.
11. **PSA is enforced per namespace.** `naslos` and `naslos-privileged` are
    `privileged`; the shared `naslos-apps` is **`baseline`** and
    `naslos-apps-priv` is `privileged`; the per-app pools `naslos-app-1..32` are
    `baseline` and `naslos-app-p1..4` are `privileged`. Baseline **forbids
    `hostPath` volumes**, so managed app charts mount the platform's
    `naslos-datasets` RWX PVC; `hostPath` and `NET_ADMIN` only work in the
    privileged namespaces (a chart opts in with `privileged: true`).
12. **The node has Internet; platform pods do not, by default.**
    `naslos-workload-egress` is default-deny, so the API cannot clone a chart
    repo until `networkPolicy.gitEgress: true` (on in the node overlay; ports
    443/22/9418). Image pulls are kubelet traffic and unaffected by pod policy.
    **Apps are the exception:** per-app exposure defaults `internet: true` and
    the API applies `<app>-internet` in the app namespace (0.3.9+). Turning
    "Internet access" off is enforced only for a baseline app in its own
    isolated namespace; privileged and legacy shared namespaces always allow
    Internet and reject the opt-out. **First installs need egress before the
    wait:** the isolation policy is default-deny and the app policy used to be
    reconciled only after a successful install, so an app that blocks on
    startup network calls (Bazarr fetches releases and announcements) could
    never become ready and Helm always rolled it back. The fix (0.3.14+,
    PR #132) applies the egress policy before the Helm wait, labels it
    (`naslos.local/managed-by=naslos-api`), deletes only that policy on
    failure, and sweeps labeled policies with no record before a reserved
    namespace is reused and at startup.
13. **Channels are a source property, and authoritative.** A source that
    declares channels uses exactly those (no defaults merge). NaslosCharts has
    only `main`, so the node overlay sets `apps.officialSource.channels: {Prod:
    main}`; a channel pointing at a missing branch reports a per-source error.
14. **`make install-vm` renders the `-f` files; it is not `--reuse-values`.**
    New keys in `values*.yaml` apply, but the official source is seeded only
    when it is absent from `sources.json` — to change its URL/channels/auth,
    delete it (`DELETE /api/sources/naslos`) and restart the API so it re-seeds
    from env.
15. **Live hotfixes survive Helm upgrades — second occurrence found
    2026-11-20.** Helm only reverts fields its manifests manage, so an
    out-of-band `kubectl patch` outlives every upgrade. First occurrence
    (0.3.9, removed 2026-11-08): the API kept the `/hotfix-bin/hotfix/naslos-api`
    command and the UI served the old nginx root. Second occurrence (found by
    the VM snapshot-restore 404s): the **agent** DaemonSet still executed
    `/hotfix-bin/naslos-agent` from a `hostPath: /var/naslos-hotfix` patch — a
    pre-virt binary — while the image was correct. The chart now pins
    `command: ["/app/naslos-agent"]` so the field is helm-managed and any future
    command patch self-reverts; the stale volume/mount were patched away once
    and `/var/naslos-hotfix` on the host is inert. If an upgrade behaves like
    the old version, check the Deployment/DaemonSet `command` and extra
    volumes first. Never ship a fix as a live `kubectl patch`; put it in the
    image/chart.
16. **Wait for Authelia after `make install-vm` before running Playwright.**
    Every helm upgrade restarts OpenLDAP, and Authelia's startup check treats
    an unreachable LDAP backend as fatal (`dial tcp …:636: no route to host`
    → exit 1), so `naslos-authelia-0` crash-loops for one backoff cycle until
    OpenLDAP answers. During that window the portal challenge is flaky and
    `tests/auth.setup.ts` fails fast with `expected the Authelia portal, landed
    on https://naslos.local/`. Settling takes ~1 minute; check
  `kubectl -n naslos get pod naslos-authelia-0` shows `Ready` with a stable
  restart count before trusting a suite result. Since 0.7.79 (PR #332)
  Authelia has a chart-managed wait-for-LDAP init container (`values.yaml`
  `wait-for-ldap`), which shortens the window, but still wait ~1 minute
  after an upgrade before trusting a suite result.
17. **Cilium hostPorts are not reachable from pods on the same node** (found
    2026-11-20 via the buddy self-send). A pod dialing the node's own
    `https://<node>` (:443, Traefik's hostPort) times out at TCP connect —
    hostNetwork ports (agent :9090, vmd :9091) answer fine, so the difference
    is the hostPort plumbing, not the egress policy (even policy-free pods
    time out). The buddy sender therefore rewrites receiver URLs that resolve
    back to the node (host literal or DNS match against `NASLOS_NODE_IP`
    from the downward API; only the 443/80 entryports) to the API's own
    loopback listener, which serves the same `/api/buddy/v1/*` routes with
    the same Ed25519 auth — signatures cover the path, never the host. Any
    future in-cluster consumer of the node's public URL needs the same
    loopback/service treatment; never "fix" this by opening netpols (the
    drop is below the policy layer).
18. **The buddy replay window is a rate budget, not just replay protection**
    (found 2026-11-20 by a multi-GiB self-send). Every signed request holds a
    per-key nonce slot for 10 minutes, never evicted early; beyond the cap the
    receiver answers 401 "retry after the replay window", which the sender
    now honors with a fresh nonce and backoff (cap raised to 65536 ≈ LAN-rate
    chunk streams; sustained ceiling ≈ cap/600s requests per key). Two
    same-key sends run concurrently at their combined budget. The refusal
    wording is contract — the sender keys its retry on it.
19. **Helm owns app objects with server-side apply; a foreign field manager
    wedges every later upgrade** (found 2026-11-21). Helm v4 applies release
    objects server-side. The image-refresh pass (FR-APP-27) separately patches
    `imagePullPolicy` on the drifted container with `kubectl patch`, so the
    Deployment has a `kubectl-patch` field manager owning that field. The next
    `helm upgrade` — and its automatic rollback — fails with `Apply failed with
    1 conflict: conflict with "kubectl-patch" … imagePullPolicy`, leaving the
    release `failed` while the pods keep running the last deployed revision
    (ProjectSend, Sonarr, Prowlarr on 2026-11-21; the app job log only showed
    the minimised Helm conflict plus harmless `restricted:latest` PSA warnings
    from the baseline namespaces). Install/upgrade now pass `--force-conflicts`
    (Helm owns the app's objects) and use `--rollback-on-failure` instead of
    the deprecated `--atomic` (`rust/api/src/helm.rs`; shipped in 0.5.0). If a
    new out-of-band patcher is ever added, it reintroduces this failure.

20. **Node toggles belong in the API, not Helm** (0.7.79 onwards; the trigger
    was found 2026-11-22). The web upgrader rebuilds Helm from only the eight
    installer keys (`rust/api/src/upgrade/overrides.rs`) with `--reset-values`
    from the pack's `values-installer.yaml`, so *any* other Helm value is reset
    by a UI upgrade. The 0.7.0 UI upgrade reset `buddy.enabled` to `false` and
    dropped `buddy.receiveHostPath` (Playwright caught it as a Buddy 503); 0.7.6
    repeated it and also applied the installer Traefik values (gotcha #21).
    Since 0.7.79, settings that must survive an upgrade live in
    `/var/lib/naslos/node-settings.json` (`GET|PUT /api/system/settings`), not
    in Helm: the chart always renders the capability and the API enables it at
    runtime. Buddy receive is the first tenant — on the first upgrade from an
    older build the upgrader seeds the file from the *current* release's
    `helm get values` before `helm upgrade`, then ignores Helm. A runtime
    receive dataset is reached through the fixed RW `/pools` mount (not a new
    hostPath); the agent validates the dataset and the API enforces the
    subpath. The mount also carries share group 10000, so treat the API as
    able to write every share dataset (accepted residual for 1.0;
    docs/buddy-backup.md). Still compare `helm get values naslos` with
    `values-vm.yaml` after a UI upgrade for the values that remain Helm-owned
    (virt, nodeCIDR, Traefik namespaces, storage/dataset settings).

21. **Traefik's CRD provider does not watch the release namespace
    automatically** (found 2026-11-24: `https://naslos.local/` answered a bare
    404 after the 0.7.6 upgrade while every app domain kept working). With
    `rbac.namespaced: true` the upstream chart adds the release namespace to
    the Role/RoleBinding list, but the `providers.kubernetesCRD.namespaces`
    helper emits the values list verbatim when it is non-empty and never
    prepends the release namespace. Every platform IngressRoute (UI, API,
    Authelia portal, MCP, dashboard) lives in `naslos`, so omitting `naslos`
    from `traefik.providers.kubernetesCRD.namespaces` leaves them all unread —
    Traefik has no matching router and returns its own 404 for `/`, `/api/*`
    and `/authelia/*`. The base values and both overlays now list `naslos`
    first, and `scripts/audit.sh` (`check_security_rendering`) asserts the
    rendered `--providers.kubernetescrd.namespaces=naslos,…` arg. If the
    domain root 404s after an upgrade, check that argument before anything
    else.

22. **A closed ldap3 channel must count as a dead connection** (found
    2026-11-24: after the 0.7.6 upgrade the Users and Groups pages returned 500
    `listing people: op send error: channel closed`). The upgrade restarted
    OpenLDAP after the API had connected; slapd closed the TLS connection
    (`socket receive error: peer closed connection`), the ldap3 connection task
    exited, and the API kept reusing the dead `Ldap` handle. `identity::run`
    reconnects only when `is_connection_error` matches, and its fragment list
    had `response channel closed` but not the actual `op send error: channel
    closed` rendering, so every later users/groups request failed until a pod
    restart. The classifier now matches `channel closed` (test asserts the exact
    ldap3 string; shipped in 0.7.61). Any future LDAP-serving component that caches a
    connection needs the same reconnect-on-error behavior.
23. **A capability the installer profile disables must still reach the API.**
    Found in the 0.7.87 drills: the chart injected `BUDDY_KEK` only when
    `buddy.enabled` was true, and the installer profile ships it false, so on
    that profile Buddy send and the DR config backup failed with `no KEK` even
    though receive worked (API-owned state). The env is now always wired from
    the KEK Secret with `optional: true` (a missing Secret falls back to the
    identity's `kek`), and `scripts/audit.sh` asserts it renders with
    `buddy.enabled=false`. When a feature's on/off moves to node settings,
    move its *plumbing* out of the Helm gate in the same change.
24. **A Buddy peer scopes sources, and the DR source is separate.** The DR push
    writes the source `naslos-dr-config`, so the receiving peer's
    `allowedSources` must include it (e.g. `["naslos/", "naslos-dr-config"]`);
    a peer that only allows `naslos/` refuses with `not allowed to write
    naslos-dr-config`. The self peer from an earlier drill only allowed
    `naslos/`.
25. **The SMART ATA self-test log is nested.** `smartctl -j -l selftest` puts
    the ATA table under `ata_smart_self_test_log.standard.table` (not
    `.table`), and there is no top-level progress string. 0.7.87 parses both
    shapes; the 0.7.87 build read an empty table, so an ATA result never
    finalized and sat `pending` until the 2-hour stale window (the fixture had
    used the wrong shape).
26. **Talos 1.15: `cluster.etcd` cannot coexist with `EtcdCAConfig` +
    `EtcdMemberConfig`.** `gen config` emits both documents; a patch carrying
    `.cluster.etcd` fails validation. Put `advertisedSubnets`/`listenSubnets`
    on an `EtcdMemberConfig` document (both bootstrap patches do; `audit.sh`
    asserts it and that `cluster:` is gone). A **saved legacy config** (only
    the top-level `cluster.etcd`, as production had) still validates and boots
    on 1.15; it can be patched through `cluster.etcd` (the 2026-12-31
    production fix applied the LAN subnet pins that way).
27. **Talos 1.15 installer image path is `factory.talos.dev/metal-installer/…`.**
    The legacy `/installer/` registry path still resolves at v1.15.0 but is
    deprecated. Every builder must move together: the
    `build-install-pack.sh` gate, both machine-config patches, both Rust
    `talos_installer_image` helpers and the docs. `talosctl upgrade --image` is
    mutually exclusive with `--talos-version`/`--schematic-id`/`--secure-boot`.
28. **Talos 1.15 `gen config` defaults changed.** `--kubernetes-version`
    defaults to 1.38.0 (pass the pack pin v1.37.0 in `make bootstrap-vm` and
    the installer engine) and `--install-image` defaults to its own stock
    `metal-installer` reference (the template's `machine.install.image`
    overrides it; the stock `UnattendedInstallConfig` must still be stripped).
29. **Talos 1.15 upgrade mechanics.** Nodes ≥1.14 use the LifecycleService path:
    it pulls+installs synchronously before issuing reboot (allow ample
    `TALOS_TIMEOUT`; `--wait=false --drain=false` still accepted, `--force`/
    `--preserve`/`--stage` are deprecated legacy flags). CRI waits for the TPM
    lock (also in 1.14.9) — check `talosctl get volumestatus` is `ready` before
    upgrading. Kubelet image GC defaults change to 75/65% on upgrade. New
    1.15 configs enable `trustdCheckExtKeyUsage`, `DiskSMARTConfig` and
    KubePrism readiness; upgraded configs keep 1.14 behavior unless patched.
30. **Cilium's inline manifest lives in the saved machine config.** On an
    existing node a new `bootstrap/cilium/cilium.yaml` is NOT picked up by a
    Helm/chart upgrade or a Talos package swap: `KubeInlineManifestConfig` is
    only re-applied from the machine config, so patching it requires
    `talosctl apply-config --mode=no-reboot` (or `patch machineconfig`). This
    blocks the deferred Kubernetes 1.38 / Cilium 1.21 upgrade until the new
    manifest is applied.

## History

Release history and earlier sessions are kept in
[`docs/archive/ai-handoff-log-2026-11-08.md`](docs/archive/ai-handoff-log-2026-11-08.md)
and the GitHub releases. Per-topic reference documentation lives in `docs/`
(`spec.md`, `api.md`, `deployment.md`, `operations.md`, `app-catalog.md`,
`dynamic-dns.md`, `buddy-backup.md`, …).
