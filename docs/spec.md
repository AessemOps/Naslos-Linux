# Naslos System Specification

**Version:** 0.10.0 · **Status:** Normative · **Supersedes:** none (complements the topical docs in this directory)

This document is the complete normative specification of Naslos. It defines
*what the system MUST do* — requirements, contracts, data models, and
acceptance criteria. The other documents in `docs/` describe *how it currently
does it*; where they disagree with this spec, this spec wins. Where the
implementation lags a requirement, the requirement is marked **[OPEN]** and
tracked in `AI_Handoff.md` (current state) and
`docs/AUDIT-2026-09-19-REPORT.md` (findings and remaining work; the historical
code-review list is in `docs/archive/`).

The key words **MUST**, **MUST NOT**, **SHOULD**, **SHOULD NOT**, and **MAY**
are to be interpreted as described in RFC 2119.

---

## 1. Overview

### 1.1 Product definition

Naslos is a user-friendly NAS distribution built on **stock Talos Linux**.
It layers ZFS storage management, an app catalog, SMB/NFS/Time-Machine
shares, LDAP-backed single sign-on, monitoring, and notifications on top of an
unmodified Talos installation, administered through a web UI.

### 1.2 Goals

1. Talos upgrades MUST remain clean (`talosctl upgrade`) — no base-image
   modification, ever.
2. A single password MUST grant access to the web UI, SMB, NFS, and Time
   Machine.
3. ZFS pool lifecycle (create, import, destroy, monitor) MUST be doable from
   the web UI without shell access.
4. Applications from the catalog MUST be deployable and configurable from the
   web UI without writing YAML.
5. Node health (CPU, memory, disk, network, uptime) MUST be visible on the
   dashboard with at-most-seconds staleness.

### 1.3 Non-goals

- Multi-tenancy beyond LDAP users/groups.
- Talos base-image forks, custom kernels, or non-ZFS storage backends.
- Managing clusters of arbitrary size: the current release targets a
  **single-node** cluster (one control-plane node); multi-node aggregation of
  metrics is **[OPEN]**.
- Replacing Kubernetes tooling: Naslos sits on top of k8s, not beside it.
- Serving NFS from the kernel: Talos ships no kernel NFS server, so NFS is
  served in userspace by NFS-Ganesha, NFSv4 only (FR-SHR-02). NFSv3 and its
  `rpcbind`/`statd` dependencies are out of scope, as is Kerberos
  (`sec=krb5`) — NFS uses AUTH_SYS. The v3 feasibility study is in
  [nfsv3.md](nfsv3.md) and its conditions are the `[OPEN]` FR-NFS3
  requirements.
- Unattended unlocking of ZFS encrypted datasets: the v1 model is a per-dataset
  keyfile in a Kubernetes Secret plus an explicit administrator unlock after
  boot (FR-ENC), because Talos `zfs-service` imports pools but does not load
  keys. TPM/KMIP key custody, automatic unlock, SED/OPAL, and in-place
  conversion of an existing dataset (ZFS cannot do it) are out of scope. See
  `docs/dataset-encryption.md`.

### 1.4 Target platform

| Constraint | Requirement |
| --- | --- |
| OS | Stock Talos Linux with the official `siderolabs/zfs` and `siderolabs/netbird` Image Factory extensions (`netbird` inert until configured) |
| Cluster | Kubernetes ≥ 1.30 across the `naslos` and `naslos-privileged` namespaces |
| Architecture | amd64 |
| Deployment | Helm umbrella chart `charts/naslos` |

---

## 2. System architecture (normative)

### 2.1 Components

| Component | Kind | Role |
| --- | --- | --- |
| `naslos-api` | Deployment | The brain: Talos API + K8s API + ZFS orchestration + HTTP API for the UI |
| `naslos-agent` | privileged DaemonSet (hostNetwork) | Executes `zpool`/`zfs` via `chroot /host`, and is the only writer of the rendered share configuration on the host (`/var/lib/naslos/shares`) |
| `naslos-files` | Deployment in `naslos-privileged` (FR-FILE) | Privileged root broker + per-user worker plus an unprivileged extractor sidecar for the file browser and dataset scan; API-pod ingress only, no Internet egress |
| `naslos-ui` | Deployment (nginx, static SvelteKit) | Dashboard, wizards, terminal, admin pages |
| `naslos-samba` | DaemonSet (hostNetwork) | Serves SMB on the node's :445, reloads on config change, imports the account mirror, advertises via mDNS/WSD |
| `naslos-openldap` | StatefulSet | Identity store (users, groups, password hashes) |
| `naslos-traefik` | Deployment | Ingress (IngressRoutes), TLS termination, forwardAuth to Authelia |
| Authelia | StatefulSet | Web SSO / 2FA against OpenLDAP. The API restarts `naslos-authelia-0` (pod delete) when the runtime SSO fragments change (FR-APP-15) |
| ntfy | (external server, no bundled chart) | Push notifications for system events (`ntfy.sh` or self-hosted) |
| `zfs-service` | Talos system service | Auto-imports pools at boot (`zpool import -fal`) |

### 2.2 Trust boundaries and security requirements

- **SEC-1** — `naslos-agent` MUST run privileged (host mounts + `chroot /host`)
  solely to execute ZFS commands; it MUST NOT expose any endpoint that runs
  arbitrary shell input. All command arguments MUST be generated server-side.
- **SEC-2** — LDAP client connections MUST use LDAPS (TLS) with a CA cert
  (`LDAP_USE_TLS=true` default).
- **SEC-3** — `naslos-api` MUST only honor Traefik-injected authentication
  headers (`Remote-User` etc.) from requests originating in `TRAEFIK_CIDR`
  (default `10.244.0.0/16`). A request without a peer address MUST be refused
  (fail closed).
- **SEC-15** — Unsafe HTTP methods MUST be refused when the browser labels the
  request cross-site (`Sec-Fetch-Site`), when `Origin` does not match the
  request host, or when a body-bearing write does not declare
  `application/json`; non-browser clients that send neither header remain
  supported.
- **SEC-16** — A WebSocket upgrade MUST be refused unless a present `Origin`
  is exactly `https://<request Host>` including the port. `http` is refused,
  SSO domains are not an expansion, and a path/query in the header is
  refused. Non-browser clients that send no `Origin` remain supported.
  *(R-028a; tests `same_authority_over_https_is_allowed`,
  `a_port_mismatch_is_refused`, `http_and_opaque_origins_are_refused`,
  `an_sso_domain_is_not_an_origin_expansion`)*
- **SEC-17** — The MCP endpoint MUST authenticate clients with operator-created
  bearer tokens: the stored form is a SHA-256 hash compared in constant time,
  the plaintext is shown exactly once at creation, every token carries one
  scope (read < write < full), and `tools/call` MUST re-check both the scope
  and (for full-scope destructive tools) an explicit `confirm` argument equal
  to the resolved target before dispatch. The endpoint MUST refuse every
  request while MCP is disabled (404), apply the SEC-10 proxy trust checks
  with no opt-out, refuse a foreign `Origin` (SEC-16 rules), and block a
  presented token digest and a source address after ten failed attempts
  inside five minutes. A valid token is verified before the backoff table and
  MUST NOT be blocked by another client's failures; expiry is range-checked
  on create and an unparsable stored `expiresAt` fails closed. *(contract
  tests: `the_full_chain_rejects_every_shortcut`, `disabled_answers_404`,
  `failures_block_the_bad_token_but_never_a_valid_one`,
  `a_read_token_cannot_call_a_write_tool`,
  `a_full_tool_without_confirm_is_refused_before_dispatch`,
  `forged_identity_cannot_bypass_the_public_auth_layers`,
  `an_out_of_range_expiry_is_rejected_not_wrapped`,
  `a_malformed_expiry_fails_closed`)*
- **SEC-18** — Traefik MUST NOT hold cluster-wide Secret read: it MUST run with
  namespaced RBAC (a Role/RoleBinding in the release namespace, the shared app
  namespaces and every per-app isolation namespace), watch only those
  namespaces through the CRD provider, and render no Traefik
  ClusterRole/ClusterRoleBinding. The residual (all Secrets inside the watched
  namespaces, because per-domain TLS Secret names are dynamic) MUST be
  documented. *(audit `check_security_rendering`)*
- **SEC-19** — Authelia MUST mount a `ca.crt`-only Secret for LDAPS trust, never
  the LDAP server private key; it MUST run non-root with all capabilities
  dropped, no privilege escalation, RuntimeDefault seccomp and a read-only root
  filesystem with explicit writable mounts (`/config` PVC, `/tmp` emptyDir). A
  one-shot ownership init container MAY run as root with only
  CHOWN/DAC_OVERRIDE/FOWNER to make a legacy root-owned `/config` PVC writable;
  the Authelia container itself stays non-root.
  *(audit `check_security_rendering`)*
- **SEC-20** — The Samba and NFS containers MUST run with `drop: [ALL]` and only
  the capabilities their datastore operations need, no privilege escalation,
  RuntimeDefault seccomp and a read-only image root with explicit writable
  volumes. The OpenLDAP admin password MUST reach the server as a mounted file,
  and the slapcat backup Job MUST run non-root with no service-account token,
  resource limits and the same container hardening. *(audit
  `check_security_rendering`)*
- **SEC-21** — Beyond the existing public `/api/health` and `/api/ready`
  probes (and the bearer-token-guarded `/mcp` endpoint, which is not behind
  Authelia), the ONLY unauthenticated user-facing HTTP exception is the
  share-link listener (FR-LINK): `naslos-api` MAY open a second
  listener on `:8081` serving only `/s/*`, with no admin/API route mounted and
  no SPA. No
  Authelia bypass MAY be added to the `/api` rules: the LAN/NetBird route
  `https://<naslos host>/s/<token>` targets `:8081` with an `ipAllowList` of
  LAN and NetBird CIDRs, and the admin-opted-in public
  `https://share.<domain>/s/<token>` is rendered at runtime in the apps
  namespace with the domain's wildcard TLS Secret, client identity headers
  stripped and security headers added. Every access MUST re-resolve the
  creator, open the bound path as that user, and answer every failure
  (disabled creator, lost permission, locked dataset, expiry, revocation,
  replacement, unknown token) with the same generic 404. Tokens MUST be 256
  random bits stored only as SHA-256, redacted from logs and audit records,
  and subject to per-IP/per-link rate limits, password backoff and a global
  concurrent-download cap; responses MUST be `no-store`,
  `Referrer-Policy: no-referrer` and `noindex`.
  *(tests: `tests/share_links.rs::share_router_mounts_only_s_routes_without_api_or_auth`,
  `routing::tests::public_share_route_is_isolated_with_security_headers_and_no_auth`,
  `tests/share_links.rs::generic_404_for_every_access_failure`,
  `tests/share_links.rs::rate_limits_per_ip_and_global_concurrent_download_cap`,
  `share_links::tests::token_is_256_bits_and_store_never_keeps_plaintext`,
  `tests/share_links.rs::password_post_sets_scoped_cookie_and_wrong_passwords_back_off`,
  `tests/share_links.rs::management_create_list_revoke_audits_and_never_reveals_tokens`,
  and the render/route assertions in `scripts/audit.sh`)*
- **SEC-22** — The `naslos-files` file service (FR-FILE) MUST be
  reachable only from the API pod on a pod-network Service (never
  `hostNetwork`), have no Internet egress, and keep a read-only root
  filesystem with only `/var/mnt` writable (`HostToContainer`). Its root
  broker MUST use the minimum capabilities (including `CAP_LINUX_IMMUTABLE`
  for the `.naslos` immutable flag), and MUST NOT switch identity per thread:
  each user request runs in a worker process dropped to that user's
  `uid`/`gid`/supplementary groups with `no_new_privs` and every capability
  removed before touching a user path (umask `0007`). An unprivileged
  extractor sidecar with no data mounts, dropped capabilities and CPU, memory,
  time and output limits MUST parse hostile documents; they MUST NEVER be
  parsed as root. *(tests: `server::handlers::tests::every_api_route_requires_the_token`,
  `worker::tests::rejects_any_residual_capability_or_wrong_identity`,
  `extract::tests::unix_socket_roundtrip_and_limits`, and the rendered
  chart/sidecar assertions in `scripts/audit.sh`)*
- **SEC-4** — The user's LDAP password MUST be mirrored to Samba's passdb as
  an NT hash at password-change time; plaintext passwords MUST NOT be stored
  anywhere.
- **SEC-5** — Service secrets (`LDAP_BIND_PASS_FILE`, ntfy topic tokens) MUST be
  injected by the Helm chart, never baked into images.
- **SEC-6** — Backup peer requests MUST authenticate with the peer's own Ed25519
  key and MUST NOT be served on the strength of the interactive-proxy identity
  header (a peer cannot complete an interactive login). The receive API MUST be
  discoverable only where the API already is: no additional listener, port or
  ingress is introduced for peers.
- **SEC-7** — The endpoints that authorize or revoke backup peers MUST require
  evidence of an authenticated session through the owner gate (SEC-10), not the
  mere presence of an identity header.
- **SEC-8** — A receiver MUST validate every path component derived from a peer's
  input (source names) and MUST confine the received data to the dataset it was
  given: the receive dataset is the only read-write host path the API Deployment
  may hold.
- **SEC-9** — The agent's streaming backup endpoints MUST NOT be reachable from
  outside the cluster (the agent Service stays ClusterIP/headless) and MUST be
  limited to server-generated command lines: a caller may name a dataset and a
  snapshot, nothing more.
- **SEC-10** — Every owner-facing API route MUST require proof that the request
  came through the authenticating proxy: a shared secret, generated by the chart
  into a Secret, injected by a Traefik middleware, and compared in constant time.
  An identity header without it MUST NOT authorize anything, the API MUST refuse
  to start when the secret is unset, and there MUST be no opt-out that serves
  owner routes without it.
- **SEC-11** — The privileged, host-networked agent MUST require a bearer token
  on every endpoint except its health probe, MUST compare it in constant time,
  MUST refuse to start without one, and MUST NOT expose any opt-out that turns
  the check off.
- **SEC-12** — A one-time enrollment token MUST be single use across restarts (the
  record MUST survive a process restart), and an existing peer's name MUST NOT be
  re-keyed without an explicit revoke: otherwise a leaked token could substitute a
  peer's key while the owner's peer list looked unchanged.
- **SEC-13** — Owner-facing job identifiers MUST be unguessable (at least 128 bits):
  they are the handle for inspecting and cancelling a running transfer.
- **SEC-14** — A receiver's replay cache MUST survive a process restart (a request
  captured just before a restart MUST NOT be replayable inside the clock-skew
  window), MUST be bounded in memory per key, and MUST reject a nonce that is not
  the expected shape before storing it.

### 2.3 Request flow (normative)

```
Browser → Traefik (TLS, IngressRoute) → forwardAuth (Authelia → OpenLDAP)
       → naslos-ui (static) ── XHR /api/* ──► naslos-api ──► Talos API / K8s API
                                              │
                                              ├─► naslos-agent (zpool/zfs on node)
                                              └─► naslos-files (broker/worker) ──► /var/mnt
Link recipient → Traefik → naslos-api :8081 (share routes only, SEC-21)
```

The file service also runs an extractor sidecar that receives file bytes over
a Unix socket and has no data mounts; the API alone talks to model providers
(FR-FILE, FR-LINK, FR-RAG).

---

## 3. Functional requirements

Requirement IDs are stable: never renumber, only deprecate.

### 3.1 Storage — ZFS (`FR-STO`)

- **FR-STO-01** — The system MUST create ZFS pools with best-practice
  defaults: `ashift=12`, `compression=zstd`, `xattr=sa`,
  `acltype=posix`, `atime=off`. (`posixacl` is only a `zfs set` input alias;
  OpenZFS 2.x stores and reports the property as `posix`.)
- **FR-STO-02** — The disk wizard MUST advise a topology (mirror / RAIDZ1 /
  RAIDZ2) from the number and size of selected disks. "Create another pool"
  MUST start a clean run (no inherited disks, name, topology or wipe
  confirmations) and reload the disk inventory.
- **FR-STO-03** — Pools MUST be importable from the UI when they exist on
  disk but are not yet imported (`zpool import` discovery + import). Import
  MUST NOT mount (`zpool import -N`): the agent MUST enumerate the stored
  mountpoints, remap anything outside `/var/mnt/<pool>/…`, and only then mount
  each dataset deliberately. `zpool import -f` MUST require an explicit
  `confirm=<pool>` (or `confirm=all`) instead of being the default. *(tests:
  `zfs_safety::import_uses_no_mount_then_remaps_and_mounts_deliberately`,
  `zfs_storage_safety::a_forced_import_needs_a_matching_confirmation`,
  `http_contract::a_forced_import_requires_confirmation`)*
- **FR-STO-04** — Pools MUST auto-import at boot via `zfs-service`
  (`zpool import -fal`).
- **FR-STO-05** — Pool deletion MUST require explicit user confirmation and
  MUST NOT be undoable (the UI MUST state this).
- **FR-STO-06** — Pool health view MUST expose: device tree, IO stats, scan
  state, and error summary (from `zpool status` / `zpool iostat`). The page
  MUST follow a changed pool route parameter and reload that pool's health,
  datasets and schedules instead of reusing the previously opened pool.
- **FR-STO-07** — Datasets and snapshots on a pool MUST be creatable and
  listable from the UI via the agent. Dataset names MUST be validated
  (ZFS-safe per component, no traversal, no snapshot `@`), and creation MUST
  only set a safe property subset (`compression`, `quota`, `recordsize`,
  `atime`, `copies`, `readonly`, `special_small_blocks`) so a request cannot
  place a dataset outside the pool (e.g. `mountpoint=/`). `special_small_blocks`
  MUST be `0`/`none` or a power of two from 512 bytes to 1M. *(tests:
  `zfs::dataset::tests::special_small_blocks_must_be_a_power_of_two`)*
- **FR-STO-08** — A pool MUST be growable from the UI by attaching disks
  (`zpool add`). The API MUST refuse a disk that is not a whole disk the node
  reported as usable (so the system disk and a mistyped path are rejected) and
  MUST refuse a disk that already belongs to a pool **even with `force`**, since
  that would overwrite the owning pool's label. The UI MUST state, before the
  operation, that a redundancy-less vdev lowers the pool's fault tolerance and
  that the change is not reversible.
- **FR-STO-09** — Dataset destruction MUST be explicit: EVERY dataset destroy
  MUST require `confirm` equal to the full dataset name, a non-empty dataset
  MUST require the recursive flag (the UI MUST say what that destroys), and a
  pool's root dataset MUST NOT be destroyable through the dataset API. A zvol
  MUST be refused and is only deletable through `/api/zvols`; a dataset owned by
  a VM (`<pool>/vms/…`), an app-attached registered dataset, or a replication
  job MUST be refused with `409` naming the owner. A share guard MUST match
  component boundaries in both directions (the dataset is inside a share path
  **or** a share path is inside the dataset) and MUST fail closed when the share
  store is not loaded. Create/destroy/zvol-create/receive/rollback MUST be
  serialized per dataset name in both the API and the agent, the destroy MUST be
  bound to the GUID the API listed (not the reusable name), the path MUST be
  re-validated immediately before the call, and a busy dataset MUST return
  `409` naming the consumer. The UI MUST require the operator to type the
  dataset name before **every** destroy (plain or encrypted) and MUST send
  `confirm=<dataset name>` only after that prompt succeeds. *(tests:
  `zfs_storage_safety::*`, `zfs::tests::destroy_guard_*`,
  `zfs_dataset::destroy_dataset_*`, `http_contract::a_busy_zvol_delete_is_409`)*
- **FR-STO-10** — Scheduled snapshots MUST be creatable, listable, updatable and
  deletable per dataset (`GET|POST|DELETE /api/storage/schedules`, kind
  `snapshot`) with a cadence (hourly/daily/weekly, UTC `runAt`), an optional
  recursive flag, and a keep count (0 = keep all, at most 1000). At most one
  **enabled** snapshot schedule may cover a dataset: an exact target or a
  recursive ancestor/descendant overlap MUST be refused (the shadow-copy name
  carries no schedule id, so both would write the same snapshot), while a
  disabled duplicate is allowed. On load, a 0.6.0 store that already has
  overlapping enabled schedules MUST keep the first in id order enabled and
  disable the rest with an explanatory `lastError`, so the upgrade neither
  collides nor blocks their updates. Every run MUST
  create the snapshot through the agent with the shadow-copy-compatible UTC
  name `naslos-%Y-%m-%d_%H-%M-%S` and MUST record the owning schedule in the
  snapshot's `user:naslos:schedule=<id>` user property **atomically in the same
  `zfs snapshot -o user:naslos:schedule=<id>` call** (every descendant
  snapshot of a recursive run). A current agent has no created-but-untagged
  window; if the atomic create fails, the run records `failed` and creates
  nothing. A rolling upgrade against an older agent verifies the property after
  create and falls back to the property write; if ownership still cannot be
  proven, the run best-effort removes **every snapshot of that run** (the root
  and every recursive descendant) that a successful metadata read proves has
  no `user:naslos:schedule` owner. An unreadable or failed metadata read
  removes nothing, so a transient error never destroys a valid recovery point.
  The ownership failure is non-retryable, so a 60 s retry cannot accumulate
  leaks. Retention MUST delete only snapshots whose
  property equals that schedule's id, keeping the newest N per dataset; a
  user-created snapshot (no property) or another schedule's snapshot MUST NEVER
  be removed. For one release after the 0.6.0 rename, retention MUST also treat
  a property-less legacy `naslos-auto-<schedule>-<UTC timestamp>` name as owned
  by that schedule so older snapshots do not orphan. The agent property surface
  is limited to that one fixed property (a validated value; no arbitrary
  property passthrough). The API and agent MUST expose the property only through
  the validated snapshot-property set/list routes. The schedule's `lastRun`,
  `lastResult`, `lastError` and `nextRun` MUST persist
  on the state volume, a run missed while the API was down MUST fire once at
  startup, and a failed run MUST be recorded without disabling the schedule.
  A run that cannot reach the agent MUST be retried on the next tick within a
  bounded window (one hour) instead of consuming the cadence interval forever;
  every retryable agent 5xx counts as transient. A schedule store that cannot
  be parsed MUST be preserved as `<file>.corrupt-<epoch>` and MUST refuse
  mutations instead of being silently replaced with an empty store.
  *(schedule tests: `snapshot_target_overlap_covers_recursive_descendants_only`,
  `loading_disables_preexisting_overlapping_schedules`,
  `legacy_060_prefix_matches_the_captured_release_fixture`,
  `a_corrupt_store_is_preserved_and_refuses_mutations`,
  `a_transient_failure_retries_then_records_a_failure_after_the_window`,
  `snapshot_schedule_tags_atomically_and_records_a_create_failure`,
  `snapshot_schedule_falls_back_when_an_old_agent_ignores_the_field`,
  `scheduled_snapshot_tags_atomically_in_one_command`,
  `snapshot_schedule_removes_a_proven_untagged_snapshot`,
  `snapshot_schedule_never_deletes_when_the_ownership_read_fails`,
  `recursive_schedule_removes_every_proven_untagged_descendant_once`,
  `non_recursive_parent_and_child_schedules_do_not_claim_each_others_snapshot`)*
- **FR-STO-11** — Each pool MUST support an optional scrub schedule (kind
  `scrub`, daily or weekly only) and a manual "scrub now"
  (`POST /api/volumes/zfs/{pool}/scrub`). The manual route MUST answer `409`
  while `zpool status` reports a scrub or resilver in progress. A scheduled run
  MUST NOT start a second scrub: it records `skipped`, or advances its next run
  without replacing an in-flight result of its own. A failed pool-health read
  MUST NOT replace an in-flight scrub's `started` result. The agent MUST run
  only `zpool scrub <validated pool>` (no user-controlled arguments), and the
  schedule's `lastResult` MUST be derived from the pool's `scan` line once the
  scrub finishes (ok only with zero errors). The UI MUST expose the schedule's
  last/next run and result on the pool page.
- **FR-STO-12** — A pool with a top-level RAIDZ vdev MUST be expandable by
  attaching ONE whole disk to that vdev (OpenZFS 2.4 `zpool attach <pool>
  <raidzN-M> <disk>`, RAIDZ expansion). The agent MUST name an existing
  top-level `raidzN-M` read from `zpool status` (never a caller-supplied
  attach target; an omitted `vdev` selects the pool's only RAIDZ vdev and is
  refused when several exist), MUST run `zpool` argv-only, and MUST apply the
  FR-STO-08
  disk guards (whole disk under `/dev`, not in any pool even exported, not
  mounted or held). The API route (`POST /api/volumes/zfs/{pool}/raidz/expand`)
  MUST require `confirm` equal to the disk path, MUST record an audit event
  (automatic for the owner mutation), and MUST answer `409` while a
  scrub/resilver **or another RAIDZ expansion** is running. The agent MUST
  parse the `expand:` block of `zpool status` into the pool status model
  (`copied`, `total`, `percent`, `rate`, `remaining`) and the UI MUST show the
  expansion and its progress on the pool page together with a warning that the
  expansion cannot be undone. *(tests:
  `zfs::operations::tests::parse_expand_reads_an_in_progress_block`,
  `zfs::operations::tests::parse_expand_reads_a_completed_block`,
  `zfs::topology::tests::attach_blocker_*`,
  `zfs_agent::raidz_expand_requires_the_typed_confirmation`,
  `zfs_agent::raidz_expand_is_refused_while_an_expansion_runs`,
  `zfs_agent::raidz_expand_attaches_to_the_named_vdev_argv_only`,
  `zfs_agent::expand_raidz_selects_the_only_vdev_when_none_is_named`)*
- **FR-STO-13** — A pool MUST accept a hot spare (`zpool add <pool> spare
  <disk>`) and MUST remove an idle spare (`zpool remove <pool> <disk>`). The
  routes MUST refuse a non-spare on removal and MUST refuse removing a spare
  that is currently `INUSE` (comparing the caller's `/dev/...` path with the
  bare node `zpool status` prints), MUST apply the FR-STO-08 disk guards, and
  MUST expose the spares and the `special` vdev as their own fields on the
  pool status model (the data `config` tree stays free of group rows).
  **No ZED service runs on this node** (the `siderolabs/zfs` extension ships
  the `zed` binary, but only `ext-zfs-service` — which imports pools — runs, so
  nothing consumes ZED events). The API MUST therefore substitute for ZED:
  the health watcher MUST auto-activate a spare **only** when the pool opts in
  via the user property `naslos:spare-autoreplace=on` on the pool root
  dataset, and MUST leave a pool without the property (every pool that predates
  this release) OFF. A pool created by this release MUST default the property
  ON. Activation MUST run `zpool replace` through the agent and MUST meet all
  of these guards, failing safe rather than acting:
  - the FAULTED leaf (or a leaf in `UNAVAIL`/`REMOVED`, treated as faulted)
    MUST be seen in **two consecutive** watcher passes for the same vdev path
    before any replacement; a recovered vdev MUST reset the count;
  - nothing MUST be activated while a resilver or scrub is in progress;
  - a vdev MUST be activated at most once: a persisted latch (versioned JSON,
    atomic write, migrate on load, fail closed on a newer schema) MUST record
    the attempt, and a failed `zpool replace` MUST alert once and MUST NOT be
    retried on a later pass;
  - one `AVAIL` spare MUST be chosen deterministically (lowest vdev path) when
    several are available;
  - a successful activation and a failed one MUST each send exactly one alert
    and write one audit entry.
  The API MUST expose the opt-in as `GET`/`PUT
  `/api/volumes/zfs/{pool}/spare-autoreplace` (admin; the PUT is audited) and the UI MUST
  offer a toggle on the pool page. Without an activated spare or opt-in, the UI
  and the API response MUST still say a failed disk is replaced manually with
  `zpool replace`; auto-failover MUST NOT be claimed without evidence.
  *(tests: `zfs::topology::tests::spare_members_*`,
  `zfs::topology::tests::an_in_use_spare_is_detected_across_dev_aliases`,
  `zfs_agent::remove_spare_only_removes_a_real_idle_spare`,
  `zfs_agent::remove_spare_refuses_an_in_use_spare_by_dev_path`,
  `zfs_agent::create_pool_enables_spare_autoreplace_by_default`,
  `zfs_agent::spare_autoreplace_property_reads_absent_and_set`,
  `spare_autoreplace::tests::a_healthy_pool_reports_no_fault`,
  `spare_autoreplace::tests::first_pass_waits_for_confirmation`,
  `spare_autoreplace::tests::second_pass_activates`,
  `spare_autoreplace::tests::resilver_blocks_activation_and_preserves_counter`,
  `spare_autoreplace::tests::already_latched_vdev_never_activates_again`,
  `spare_autoreplace::tests::a_second_pool_does_not_reset_the_first_pools_counter`,
  `spare_autoreplace::tests::a_latched_leaf_does_not_block_a_second_faulted_vdev`,
  `spare_autoreplace::tests::attempting_latch_survives_a_crash_before_the_result`,
  `spare_autoreplace::tests::prune_missing_pools_drops_only_absent_pools`,
  `spare_autoreplace::tests::spare_pick_is_deterministic`,
  `spare_autoreplace::tests::property_parsing_defaults_off`,
  `spare_autoreplace::tests::newer_schema_fails_closed`,
  `spare_autoreplace::two_passes_activate_once_then_stop`,
  `spare_autoreplace::an_opted_out_pool_never_activates`,
  `spare_autoreplace::a_running_scrub_blocks_activation`,
  `spare_autoreplace::a_failed_replace_is_latched_and_not_retried`,
  `spare_autoreplace::a_second_pool_does_not_reset_the_first_pools_activation`,
  `spare_autoreplace::a_transient_optin_error_skips_the_pool_without_activating`,
  `zfs_pool_topology::spare_autoreplace_put_forwards_to_the_agent`,
  `zfs_pool_topology::spare_autoreplace_unknown_pool_is_404_not_400`,
  `http_contract::spare_autoreplace_put_requires_enabled`)*
- **FR-STO-14** — A pool MAY be given a mirrored **special (metadata) vdev**
  (`zpool add <pool> special mirror <d1> <d2>`). Only a mirror of exactly two
  disks MUST be accepted; a single-disk special vdev MUST be refused. When the
  pool's data vdevs tolerate more than one failure, the request MUST require
  `confirm` equal to the pool name before the mirror (which tolerates one) is
  added. The UI MUST warn, before the operation, that a special vdev on a RAIDZ
  pool can never be removed and that losing it loses the pool. Dataset creation
  MUST accept `special_small_blocks` (FR-STO-07). *(tests:
  `zfs::topology::tests::data_tolerance_is_the_worst_data_vdev`,
  `zfs_agent::add_special_requires_a_two_disk_mirror`,
  `zfs_agent::add_special_needs_the_pool_name_when_the_data_tolerates_two_failures`,
  `zfs_agent::add_special_builds_the_special_mirror_argv`)*
- **FR-STO-15** — A pool MAY be given a **separate log (SLOG/ZIL) vdev**
  (`zpool add <pool> log <disk>`) and an idle plain log vdev MUST be removable
  (`zpool remove <pool> <log>`). A pool has at most one `logs` group; a second
  add MUST be refused. The routes MUST apply the FR-STO-08 disk guards (refuse a
  disk already in use, a disk owned by an exported pool, and a non-`/dev`
  path), MUST answer `409` while a RAIDZ expansion, scrub or resilver is
  running, and MUST refuse
  removing a device that is not a plain top-level `logs` member (a whole
  `mirror-N` log group is replaced with `zpool replace`, not removed). The
  agent MUST expose the `logs` vdevs as their own field on the pool status model
  (the data `config` tree stays free of group rows). The UI MUST state, before
  the operation, that losing the SLOG costs write performance only (ZFS falls
  back to the main vdevs), never data. *(tests:
  `zfs_agent::the_logs_group_is_exposed_beside_the_data_tree`,
  `zfs_agent::add_log_builds_the_log_argv`,
  `zfs_agent::add_log_refuses_a_second_logs_group_without_running_add`,
  `zfs_agent::add_log_refuses_while_an_expansion_is_in_progress`,
  `zfs_agent::add_log_refuses_while_a_scrub_runs`,
  `zfs_agent::a_pool_named_like_group_is_not_treated_as_that_group`,
  `zfs_agent::a_pool_named_logs_with_a_real_logs_group_surfaces_both`,
  `zfs_agent::add_log_refuses_a_disk_in_use`,
  `zfs_agent::add_log_refuses_a_disk_of_an_exported_pool`,
  `zfs_agent::remove_log_removes_a_plain_log_member_only`,
  `zfs_agent::remove_log_refuses_a_non_log_disk`,
  `zfs_agent::remove_log_refuses_a_mirrored_log_group`,
  `zfs_agent::remove_log_refuses_when_the_pool_has_no_logs`,
  `log_add_forwards_a_dev_path_to_the_agent`,
  `log_add_refuses_a_path_outside_dev`,
  `log_add_is_refused_while_an_expansion_runs`,
  `log_remove_requires_a_dev_path_or_a_bare_node`,
  `log_remove_accepts_the_bare_node_the_health_endpoint_printed`)*
- **FR-STO-16** — A pool MUST support replacing a failed member disk and the
  per-vdev lifecycle actions, all argv-only with no shell interpolation:
  - **replace** (`zpool replace [-f] <pool> <old> [<new>]`): `<old>` MUST be a
    disk member read from `zpool status` (never an arbitrary string); `<new>`
    MAY be empty for an in-place replacement, a free whole disk, or a hot spare
    of the same pool. A replacement disk MUST pass the SAME FR-STO-08 guard as
    add-vdev (usable whole disk, in no active/exported pool, no ZFS label), and
    a disk carrying another filesystem signature MUST require the explicit
    `wipeConfirmed` acknowledgement the add-vdev flow uses. The HOT SPARES of
    the same pool MUST be offered as replace targets even though `/api/disks`
    marks them `inPool`/`zfs_member`: the API MUST resolve a spare from the
    agent's OWN `zpool status` health (never trust the client), MUST accept only
    an `AVAIL` spare, and MUST skip the add-disk guard for it; any other
    in-pool or labelled disk MUST still be refused. The API MUST forward a
    canonical `/dev/...` path for a matched spare (normalising a spare that
    `zpool status` printed as a bare node, e.g. `sdf`), because the agent only
    writes an absolute `/dev` path; the agent's reported name is authoritative
    and the caller's path is reused only after it normalises. A RAIDZ expansion
    in flight MUST refuse the replace; a scrub or another resilver MUST NOT (the
    replace queues its own resilver).
  - **offline/online** (`zpool offline [-t]` / `zpool online [-e]`): the target
    MUST be a real member; a hot spare MUST NOT be taken offline; the only disk
    of a stripe MUST NOT be taken offline; the LAST USABLE leg of a
    mirror/raidz (counting only non-`OFFLINE`/`FAULTED`/`UNAVAIL`/`REMOVED`
    siblings) MUST NOT be taken offline; and the only usable disk of a
    single-disk `special`/`log`/`dedup` group MUST NOT be taken offline.
  - **attach/detach (mirrors)**: `zpool attach [-f] <pool> <vdev> <disk>` takes
    a top-level mirror or single-disk vdev resolved from `zpool status` (never
    a caller-supplied arbitrary target), and `zpool detach <pool> <device>`
    accepts only a member of a top-level mirror. Detach MUST count only usable
    legs, so removing the last usable leg is a validation refusal (400), not a
    `zpool` failure. A RAIDZ vdev MUST be refused here (FR-STO-12 owns
    expansion), and a scrub/resilver/expansion in flight MUST refuse attach and
    detach. **Cache (L2ARC) and `dedup` vdevs MUST be classified separately
    from data vdevs and MUST NOT be offered as a data replace or mirror attach
    target.**

  The API routes (`POST /api/volumes/zfs/{pool}/replace`, `/offline`,
  `/online`, `/attach`, `/detach`) MUST be admin-only and audited; `replace`,
  `attach` and `detach` MUST require `confirm` equal to the pool name (a disk
  is written and a resilver starts). The agent MUST parse the `scan:` block,
  including its indented continuation line, into the scan's function
  (`scrub`/`resilver`), in-progress flag, percentage, rate and remaining time;
  a `canceled`, `paused` or `none requested` scan MUST NOT be reported as a
  completed scrub (it yields no scan status), and a finished resilver
  (`resilvered …`) MUST be reported as a completed `resilver`. The UI MUST show the
  scrub/resilver progress on the pool page. The UI MUST offer **Replace disk**
  on a FAULTED/UNAVAIL/DEGRADED/REMOVED/OFFLINE leaf vdev (data, log or
  special) plus offline/online/attach/detach where valid, and MUST require the
  pool name typed before replace, attach and detach. *(tests:
  `zfs::operations::tests::parse_scan_reads_a_resilver_in_progress_with_its_continuation`,
  `zfs::operations::tests::parse_scan_reads_a_finished_scrub`,
  `zfs::operations::tests::parse_scan_reads_a_finished_resilver`,
  `zfs::operations::tests::parse_scan_does_not_report_canceled_paused_or_none_as_completed`,
  `zfs::topology::tests::disk_members_distinguish_mirror_legs_stripes_and_spares`,
  `zfs::topology::tests::mirror_attach_targets_exclude_raidz_and_resolve_a_mirror_member`,
  `zfs::topology::tests::offline_blocker_refuses_a_spare_and_the_only_stripe`,
  `zfs::topology::tests::offline_blocker_refuses_the_last_healthy_mirror_leg`,
  `zfs::topology::tests::offline_blocker_refuses_the_only_disk_of_a_single_special_and_log`,
  `zfs::topology::tests::offline_blocker_refuses_a_single_dedup_vdev`,
  `zfs::topology::tests::offline_blocker_refuses_the_last_usable_leg_of_a_mirrored_dedup_vdev`,
  `zfs::topology::tests::resolve_member_matches_a_file_backed_vdev_path`,
  `pool_health_config_omits_group_rows`,
  `zfs_agent::replace_disk_builds_the_replace_argv_argv_only`,
  `zfs_agent::replace_disk_can_replace_in_place`,
  `zfs_agent::replace_disk_refuses_a_device_that_is_not_a_member`,
  `zfs_agent::replace_disk_refuses_while_an_expansion_is_in_progress`,
  `zfs_agent::offline_disk_builds_the_offline_argv`,
  `zfs_agent::offline_refuses_a_spare_and_the_only_stripe_disk`,
  `zfs_agent::offline_refuses_the_last_healthy_mirror_leg`,
  `zfs_agent::online_disk_builds_the_online_argv`,
  `zfs_agent::attach_disk_builds_the_attach_argv_for_a_mirror`,
  `zfs_agent::attach_disk_refuses_a_raidz_vdev`,
  `zfs_agent::detach_disk_builds_the_detach_argv_for_a_mirror_member`,
  `zfs_agent::detach_disk_refuses_a_raidz_member`,
  `zfs_agent::detach_refuses_the_last_healthy_mirror_leg`,
  `replace_requires_the_typed_pool_name`,
  `replace_forwards_member_and_disk_when_valid`,
  `replace_refuses_a_disk_the_node_did_not_report`,
  `replace_refuses_the_system_disk`,
  `replace_refuses_a_disk_already_in_a_pool`,
  `replace_accepts_a_same_pool_avail_spare`,
  `replace_forwards_a_dev_path_for_a_bare_node_spare`,
  `replace_forwards_a_by_id_spare_path_unchanged`,
  `spare_replace_path_forwards_a_canonical_dev_path`,
  `replace_refuses_an_in_use_spare`,
  `replace_refuses_a_labelled_disk_that_is_not_this_pools_spare`,
  `replace_requires_wipe_confirmation_for_a_disk_with_a_signature`,
  `replace_in_place_needs_no_disk_guard`,
  `replace_is_refused_while_a_raidz_expansion_runs`,
  `replace_is_allowed_while_a_scrub_runs`,
  `offline_and_online_forward_the_member`,
  `attach_requires_the_typed_pool_name_and_a_dev_disk`,
  `attach_forwards_a_valid_mirror_target`,
  `attach_applies_the_disk_selection_guard`,
  `detach_requires_the_typed_pool_name`)*

- **FR-STO-17** — A dataset's properties MUST be editable after creation via
  `PUT /api/datasets/{name}` with an **allow-list** of exactly `compression`,
  `recordsize`, `atime`, `quota`, `refquota`, `reservation`,
  `special_small_blocks` and `snapdir`. Every value MUST be validated
  server-side with the create-path rules (`compression` closed set,
  `recordsize` a ZFS size, `atime` on/off, quotas/reservation a size or
  `none`, `special_small_blocks` `0`/`none` or a power of two from 512 bytes to
  1M, `snapdir` hidden/visible); an unknown key or value MUST be refused with
  `400` before the agent is called. The dataset MUST exist under a managed
  pool, and an encrypted dataset whose key is not loaded MUST be refused with
  an actionable message, matching the share/app locked-dataset preflight
  (FR-ENC-09). The agent MUST write only `zfs set <allow-listed key>=<value>`
  argv elements (sorted, never a shell) and MUST apply the same allow-list so a
  bypassing caller cannot set `mountpoint`, `encryption`, key material or any
  other property. The route MUST be admin-only and audited. *(tests:
  `zfs::dataset::tests::update_options_are_allowlisted_and_validated`,
  `zfs::dataset::tests::update_argv_is_sorted_and_argv_only`,
  `server::zfs::tests::dataset_update_rejects_unknown_and_invalid_properties`,
  `server::zfs::tests::dataset_mutations_refuse_a_locked_encrypted_dataset`,
  `server::zfs::tests::dataset_property_mutations_are_audited`,
  `rbac::tests::dataset_lifecycle_routes_are_admin_only`)*
- **FR-STO-18** — Per-dataset snapshots MUST be listable, creatable manually,
  destroyable, holdable and releasable through the API and the UI. The listing
  MUST expose each snapshot's exact name, creation time, `usedBytes`,
  `referencedBytes`, hold tags, whether a storage schedule owns it (`schedule`
  / `scheduleOwned` from `user:naslos:schedule`, FR-STO-10) and its clones.
  A manual create MUST validate the snapshot name; a destroy MUST require
  `confirm` equal to the full `dataset@snapshot`, and MUST be refused with a
  clear reason while the snapshot has any hold **or** clone (the agent checks
  both before building the command line). Hold tags MUST be validated (non-empty,
  no leading `-`, no whitespace/control) and are the only tag surface. Every
  route MUST be admin-only and audited. A snapshot listing MUST remain
  readable for a locked encrypted dataset (no key is needed to read snapshot
  metadata); only mutations run the locked-dataset preflight. *(tests:
  `zfs::dataset::tests::destroy_snapshot_refuses_holds_and_clones`,
  `zfs::dataset::tests::hold_and_release_build_argv`,
  `zfs::dataset::tests::hold_rows_keep_a_tag_with_spaces_and_a_real_tag_named_tag`,
  `zfs::dataset::tests::hold_parser_reads_tab_fields_and_keeps_a_tag_with_spaces`,
  `zfs::dataset::tests::holds_argv_uses_only_snapshot_paths_and_skips_unheld_snapshots`,
  `zfs::dataset::tests::a_failed_holds_read_is_an_error_not_an_empty_list`,
  `zfs::dataset::tests::snapshot_details_read_sizes_holds_schedule_and_clones`,
  `zfs::dataset::tests::snapshot_order_uses_createtxg_when_creation_ties`,
  `server::zfs::tests::hold_tags_cannot_look_like_options`,
  `server::zfs::tests::snapshot_destroy_and_rollback_require_the_typed_confirmation`,
  `server::zfs::tests::rollback_requires_acknowledgement_for_an_enabled_share`,
  `server::zfs::tests::locked_dataset_snapshots_are_listable`,
  `rbac::tests::dataset_lifecycle_routes_are_admin_only`)*
- **FR-STO-19** — A dataset rollback MUST require typed confirmation equal to
  the exact snapshot name and MUST be refused when newer snapshots exist unless
  `destroyNewer` is explicitly `true`. Even with `destroyNewer`, it MUST NOT
  silently destroy a newer snapshot that is **schedule-owned** (FR-STO-10),
  **held**, or **cloned**: the request MUST be refused and the protected
  `dataset@snapshot` paths listed. The agent MUST reuse the single rollback
  operation (VM and Buddy recovery call the same path) and, when
  `destroyNewer` is false, run plain `zfs rollback` so no newer snapshot can be
  removed. The legacy VM/Buddy callers explicitly request the old
  `zfs rollback -r` behaviour and remain subject to the protection refusal.
  The route MUST be admin-only and audited, MUST NOT acquire the per-dataset
  lock twice (the client owns it and the handler does not), and MUST refuse
  only **live writers**: a running VM (or an unverifiable supervisor) is `409`
  pointing at the VM snapshot-restore route; a running replication or cloud job
  is `409`; an enabled, unlocked share serving the dataset is `409` unless the
  request carries `acknowledgeWriters:true`; a registry dataset with
  `attachedTo` is `409` unless the same acknowledgement is given, and the route
  fails closed when the registry is not loaded. This keeps a ransomware
  recovery possible without reconfiguring shares or stopping an app. Disabled
  and locked shares are not writers. Snapshot destruction carries no live-writer risk
  and MUST NOT use this guard. Protected snapshots are those carrying
  `user:naslos:schedule`, a hold or a
  ZFS clone; replication/Buddy snapshots are not part of that predicate and
  the limitation is documented in `docs/storage-zfs.md`. *(tests:
  `zfs::dataset::tests::rollback_refuses_newer_snapshots_without_destroy_newer`,
  `zfs::dataset::tests::rollback_refuses_schedule_owned_held_or_cloned_newer_snapshots`,
  `zfs::dataset::tests::rollback_with_destroy_newer_runs_dash_r`,
  `zfs::dataset::tests::scheduled_snapshot_tags_atomically_in_one_command`,
  `server::zfs::tests::rollback_handler_completes_without_deadlock`,
  `server::zfs::tests::rollback_requires_acknowledgement_for_an_enabled_share`,
  `server::zfs::tests::rollback_refuses_a_running_replication_job`,
  `server::zfs::tests::rollback_requires_acknowledgement_for_an_attached_app`,
  `server::zfs::tests::rollback_refuses_a_vm_dataset_without_a_supervisor`,
  `server::zfs::tests::snapshot_destroy_and_rollback_require_the_typed_confirmation`,
  `rbac::tests::dataset_lifecycle_routes_are_admin_only`)*
- **FR-STO-20** — A snapshot MUST be cloneable to a new dataset in the **same
  pool**, and a clone MUST be promotable. The target MUST be a validated new
  dataset path (strict per-component charset, no traversal, no `@`, not the
  source pool's escape) and MUST be refused when it already exists or belongs
  to another pool. A snapshot that has clones MUST NOT be destroyable until the
  clone is promoted or destroyed (FR-STO-18). Clone and promote MUST be
  admin-only and audited, and all names MUST reach `zfs clone`/`zfs promote` as
  argv elements. The source name itself and any existing target MUST be refused
  before the agent call (`400`/`409`), and promote MUST refuse a dataset with no
  `origin` (not a clone). Promoting an encrypted clone MUST be refused with an
  actionable message until the key Secret name/annotation migration ships
  (documented in `docs/dataset-encryption.md`); the encryption root must never
  move ahead of its Secret. *(tests:
  `zfs::dataset::tests::clone_and_promote_validate_and_build_argv`,
  `server::zfs::tests::clone_target_must_be_a_new_name_in_the_same_pool`,
  `server::zfs::tests::clone_refuses_the_source_name_and_an_existing_target`,
  `server::zfs::tests::clone_target_check_includes_zvols`,
  `server::zfs::tests::promote_refuses_a_non_clone_and_an_encrypted_clone`,
  `zfs::dataset::tests::promote_refuses_a_non_clone_and_an_encrypted_clone`,
  `zfs::dataset::tests::destroy_snapshot_refuses_holds_and_clones`,
  `rbac::tests::dataset_lifecycle_routes_are_admin_only`)*

### 3.1.1 Disk health (`FR-DHK`)

- **FR-DHK-01** — The agent MUST report per-whole-disk SMART health (health
  status, temperature, power-on hours, wear, reallocated/pending/uncorrectable
  sectors and media/error-log counts where the device exposes them) read-only,
  and MUST NOT wake a standby disk (`smartctl -n standby`).
- **FR-DHK-02** — Unsupported or unavailable SMART MUST be reported as
  `available:false` with a reason, not as an endpoint error; the UI MUST show
  the disk as unavailable/standby while keeping its ZFS data visible.
- **FR-DHK-03** — `GET /api/disks/health` MUST merge the Talos disk inventory,
  ZFS pool/vdev state and error counters, and the agent's SMART data. The
  existing `GET /api/disks` wizard contract MUST stay unchanged.
- **FR-DHK-04** — The UI MUST provide a per-disk health page with a summary,
  a severity-sorted table (device, model/serial, pool/vdev, ZFS state, SMART
  health, temperature, hours, wear, error counters) and a refresh control.
- **FR-DHK-05** — The health watcher MUST notify on SMART `FAILED`, temperature
  above `DISK_HEALTH_TEMPERATURE_C` (default 55 °C), wear at/above
  `DISK_HEALTH_WEAR_PERCENT` (default 80 %) and ZFS vdev
  `FAULTED|OFFLINE|UNAVAIL|REMOVED`/`DEGRADED` transitions, using the existing
  `disk_failure`/`zfs_health` events. Repeated polls MUST NOT repeat an alert;
  a recovered disk/condition MUST send at most one recovery notice.
- **FR-DHK-06** — The agent image MUST bundle a pinned, checksum-verified
  `smartctl`, and the DaemonSet MUST mount the host `/sys` read-only for device
  detection. The agent endpoint MUST require the agent bearer token.
- **FR-DHK-07** — SMART self-tests MUST be available, scheduled and safe. The
  agent MUST start a short or long self-test and read the self-test log through
  dedicated routes; the test kind MUST be a closed enum (`short`/`long`) and the
  device MUST be validated as an existing whole disk under `/dev`, so no
  user-controlled command argument ever reaches `smartctl` and no alias,
  partition or traversal path is accepted. A short test MUST run weekly and a
  long test monthly per disk by default, with the cadence, an enable switch and
  the standby/scrub guards editable from the UI and persisted in the API-owned
  node-settings store (not Helm). The scheduler MUST NOT start a test while any
  pool runs a scrub or resilver **by default** (the operator MAY disable that
  guard), MUST NOT overlap a test already in progress on
  that disk, MUST skip a disk in standby by default (an operator MAY override),
  and MUST catch up at most once after a restart rather than firing every missed
  period. A refused start (a device in standby, or a start already in progress)
  MUST NOT discard the scheduler's running-test state: the agent's self-test log
  is the source of truth, so a test that is running is kept tracked across a
  restart, an aborted/interrupted test finalizes with that status instead of
  expiring as `unknown`, and a manual start MUST refuse with a conflict when the
  log reports a running test. The UI MUST show the last short/long result with its time and a
  running progress indicator, and MUST offer a run-test-now action. A completed
  failing result MUST alert once (event `smart_selftest_failed`) through the
  shared alert hysteresis, and a later passing test MUST clear the latch.
  *(tests: `smart_selftest_schedule::tests::*`,
  `zfs::smart::tests::parses_ata_self_test_log`,
  `zfs::smart::tests::ata_progress_comes_from_an_in_progress_table_entry`,
  `zfs::smart::tests::nvme_idle_is_not_running_and_table_entries_parse`,
  `zfs::smart::tests::validate_device_refuses_aliases_traversal_and_partitions`,
  `smart_selftest_schedule::tests::an_aborted_test_finalizes_instead_of_going_stale`,
  `smart_selftest_schedule::tests::running_kind_reads_the_in_progress_entry`,
  `server::tests::smart_selftest_settings_are_admin_only_validated_and_audited`)*

### 3.1.2 Dataset encryption at rest (`FR-ENC`)

ZFS native encryption created with the dataset. The design, the key-custody
decision and the threat model are in `docs/dataset-encryption.md`. Existing
datasets cannot be converted in place: `encryption` is a create-time property
and `zfs change-key` only rewraps an existing key.

- **FR-ENC-01** — Dataset encryption MUST use ZFS native encryption set at
  dataset creation, with an allow-listed cipher (`aes-128/192/256-ccm`,
  `aes-128/192/256-gcm`; `on` is the alias for `aes-256-gcm`) and an
  allow-listed `keyformat` (`raw` or `passphrase`). The API and agent MUST
  reject `keylocation` supplied by a request and MUST reject `copies=3` on an
  encrypted dataset. Encryption MUST NOT be presented as changeable on an
  existing dataset; migration MUST be a new encrypted dataset plus a
  send/receive (or copy) and the old dataset's retirement, never `zfs set`.
  Verified by
  `naslos_agent::zfs::encryption::tests::planner_matches_shared_fixture`,
  `naslos_api::dataset_encryption::tests::planner_matches_shared_fixture` and
  `key_location_is_never_caller_controlled` in both crates.
- **FR-ENC-02** — A well-formed dataset-create request with `encryption` and
  `keyformat=raw` MUST create the dataset with the request's allow-listed
  cipher after its key Secret exists. `keyformat=passphrase` MUST create a
  passphrase-keyed dataset (FR-ENC-05) with no Secret: the operator passphrase
  is supplied once and never persisted. Malformed encryption requests (unknown
  algorithms/formats, a missing `keyformat`, a request-supplied `keylocation`,
  `encryption=off` combined with key options, or `copies=3`) MUST fail
  validation. No key material is accepted as a dataset option, placed in argv,
  written to a log or echoed in an error. Verified by the planner fixtures, the
  create-option tests in both crates,
  `passphrase_create_feeds_stdin_and_never_argv`,
  `a_short_passphrase_is_refused_before_any_zfs_call` and
  `key_material_is_never_a_dataset_option`.
- **FR-ENC-03** — Key custody: each encrypted dataset MUST have its own
  generated 256-bit raw key. The key MUST be held in a Kubernetes Secret in the
  dedicated `naslos-keys` namespace and MUST NOT be returned by any API,
  written to a log, an error, the environment, argv or an `-o` property. The
  agent MUST be the only component that materialises it for ZFS, in a 0600 file
  on host tmpfs, and MUST remove that file after `zfs create` and
  `zfs load-key`. Unlock material MUST travel only over the authenticated
  API→agent channel. Verified by
  `naslos_api::dataset_encryption::tests::generated_keys_are_32_bytes_and_redacted`,
  `secret_names_are_deterministic_and_dns_safe`,
  `key_secret_parsing_refuses_mismatches_without_echoing_the_key`,
  `naslos_agent::zfs::encryption::tests::keyfiles_are_private_and_removed`,
  `create_encrypted_dataset_never_puts_the_key_in_argv` and
  `unlock_response_never_echoes_the_key`.
- **FR-ENC-04** — Unlock/lock and boot: because Talos `zfs-service` runs
  `zpool import -fal` and does not load keys, an encrypted dataset MUST be
  reported as locked (`keystatus: unavailable`) and MUST NOT be mounted or
  served until an administrator explicitly unlocks it. There MUST be no
  automatic unlock by default. Lock MUST be refused while the dataset or a
  descendant is mounted. `GET /api/datasets`,
  `GET /api/datasets/keystatus`, `POST /api/datasets/unlock` and
  `POST /api/datasets/lock` MUST expose and change the lock state, and the UI
  MUST show it. Verified by
  `naslos_agent::zfs::encryption::tests` (`unlock_loads_the_key_from_the_private_file_and_removes_it`,
  `lock_is_refused_while_mounted`, `lock_refuses_a_mounted_child`) and
  `unlock_response_never_echoes_the_key`.
- **FR-ENC-05** — Passphrase datasets: `zfs create`/`zfs load-key` with
  `keyformat=passphrase` and `keylocation=prompt`, with the passphrase fed to
  `zfs` on **stdin**. The passphrase MUST NOT be persisted (no Secret, no
  keyfile, no `-o` property), MUST NOT appear in argv, the environment, a log or
  an error, and MUST be supplied once over the authenticated API→agent channel.
  Unlock after boot re-prompts for the passphrase; there is no automatic
  unlock. A lost passphrase is unrecoverable. The UI MUST state both facts.
  A passphrase supplied for a non-passphrase create MUST be refused, never
  silently dropped. Verified by `passphrase_create_feeds_stdin_and_never_argv`,
  `passphrase_unlock_feeds_stdin_and_never_argv`,
  `a_raw_key_cannot_unlock_a_passphrase_dataset`,
  `a_short_passphrase_is_refused_before_any_zfs_call` (agent),
  `passphrases_are_single_line_and_within_bounds` (both crates) and
  `a_passphrase_on_a_non_passphrase_create_is_refused_before_the_agent` (API).
- **FR-ENC-06** — Create atomicity: the key Secret MUST exist before the
  dataset is created, and a create MUST verify the exact dataset's
  `encryption`, `encryptionroot` and `keystatus=available` rather than trusting
  the exit status of `zfs create -p` (which succeeds without applying
  properties when the target already exists). The agent MUST refuse an exact
  dataset that already exists, destroy only the dataset it just created on
  failure, and remove the transient keyfile. The API MUST delete the Secret
  only when the exact dataset is confirmed absent; if the dataset exists or its
  existence cannot be checked, the Secret MUST be kept. No dataset may exist
  whose only key copy is in process memory. Verified by
  `create_rolls_back_a_dataset_that_did_not_verify` and
  `encrypted_create_requires_a_32_byte_key_and_never_runs_zfs`.
- **FR-ENC-07** — Encrypted send/receive: replication of an encrypted source
  MUST use `zfs send -w`; `-U` (no-preserve-encryption) MUST NOT be used, and a
  non-raw send of an encrypted source MUST be refused instead of sending
  plaintext. Because a raw full stream always creates its destination and
  `zfs receive -F` is refused for encrypted datasets, the first replication of
  an encrypted source MUST target a destination that does not exist (its parent
  MUST exist), and later incrementals MUST receive into that same replica; a
  full send into an existing encrypted replica MUST be refused. A raw-received
  dataset keeps the source key: the job MUST copy the source key Secret to the
  destination (so unlock-after-boot works) and the agent MUST load that key
  before finalizing the mount. The copy MUST happen only after the destination
  slot is claimed and MUST be create-only: a leftover Secret that parses for the
  destination and holds the source key is reused, while any other existing
  Secret is refused (`409`) rather than overwritten (it may belong to another
  dataset at that name). A
  destination whose encryption state or key differs from the source MUST be
  refused, so raw and non-raw chains are never mixed; a recursive raw send MUST
  have a single encryption root, and a recursive send MUST refuse a plain tree
  that contains an encrypted descendant (a filesystem or a zvol) instead of
  streaming it decrypted.
  *(tests:
  `replication::encryption_plan_*`,
  `replication::an_encrypted_source_is_refused_before_streaming_without_a_key_client`,
  `replication::a_plain_source_never_replicates_into_an_encrypted_destination`,
  `replication::a_recursive_encrypted_source_with_two_roots_is_refused`,
  `http_contract::a_raw_receive_unlock_key_is_validated_before_any_stream`)*
- **FR-ENC-08** — FR-BUD-02 remains in force: ZFS encryption MUST NOT be
  treated as a substitute for Buddy's client-side encryption, the receiver MUST
  NOT receive or derive the KEK, and a ZFS-encrypted source MUST still be
  wrapped by Buddy. For an encrypted source, Buddy SHOULD send raw ciphertext
  (`zfs send -w`) so the API never handles plaintext; that choice MUST NOT
  change the receiver's zero-knowledge guarantee. **[IMPLEMENTED]** —
  `POST /api/buddy/send` defaults `raw: true` (an explicit `raw: false` opts
  out) and the send job passes it to `zfs send` (`rust/api/src/server/
  buddy_send.rs`); the receiver still stores only its own sealed envelope and
  never derives the KEK.
- **FR-ENC-09** — Destroying an encrypted dataset (or a subtree containing one)
  MUST require the same explicit confirmation as any destroy (the key is
  destroyed with it and the data is unrecoverable without a backup); after a
  successful destroy the API MUST delete the key Secret(s), and MUST bind that
  deletion to the encryption roots/GUIDs it verified before the destroy. Key
  deletion MUST be presented as irreversible. A locked encrypted dataset (one
  whose key is not loaded, so it has no mountpoint) MUST NOT be served: a share
  or app whose path is on, or beneath, a locked encrypted dataset MUST be
  refused on create/edit and skipped on reconcile rather than served empty or
  served from the parent dataset, and the skip MUST be visible in the API/UI
  (a share `locked` flag, an app `locked`/`lockedDatasets` status, and a
  dashboard "N datasets locked" banner linking to the unlock flow). Path
  matching MUST be component-boundary aware (`/var/mnt/tank/a` is not beneath
  `/var/mnt/tank/ab`) and MUST pick the most specific (deepest) dataset when
  encryption roots are nested, then evaluate that dataset's lock state (an
  unlocked nested encryption root is readable and MUST NOT be refused because
  an ancestor is locked). The check MUST fail closed: when the encryption
  state is unknown (the agent is unavailable or a dataset read fails) a share
  or app whose state cannot be verified MUST be refused or withdrawn, never
  served, and the API view MUST report that app as `locked: true` with
  `lockedReason: lockStateUnknown` so it does not claim a withheld app is
  served.   A share apply MUST NOT re-publish stale flags from an earlier read: on
  a dataset-read failure it MUST fail closed by pushing a config that omits
  every share whose path is on or beneath a dataset known to be encrypted from
  the last successful read (encryption is a create-time property, so that set
  cannot go stale towards serving an encrypted path) and keeps shares on
  known-plain paths serving; when no successful read has ever happened (cold
  start) it MUST omit every share whose lock state is unknown. The remembered
  encrypted set MUST be unioned across reads, not replaced: a read that omits a
  dataset (an unimported pool, a dataset created since the last listing) MUST
  NOT erase the fail-closed basis, and an entry is pruned only when a
  successful read shows the dataset still exists and is unencrypted, or the
  dataset is gone and no share references it. A failed push MUST be retried
  until the node acknowledges the config (a pending-apply flag set on *every*
  failed push whatever its cause — startup, explicit apply, a mutation or a
  lock-state push — that the periodic tick re-checks), not dropped until a
  restart. When a failed dataset read re-renders a fail-closed config that is
  content-identical to the last config the node acknowledged and nothing is
  pending, the tick MUST skip the redundant re-push rather than re-applying an
  unchanged config every interval. Every route write
  MUST pass through a single lock check, so an exposure edit cannot recreate a
  route for a locked (or unknown) dataset between reconciles. Reconcile MUST
  bring the share/app back automatically once the dataset is unlocked. A key
  change MUST run one bounded inline consumer apply and hand a failure or
  timeout to a single-flight background retry with backoff (concurrent triggers
  coalesce into at most one running chain plus one more run), releasing the
  per-root dataset guard before any long work; the single-flight slot MUST be
  released by a Drop guard so a panicking or aborted coordinator cannot leave
  it claimed forever. A periodic key-state reconcile
  (default 60 s) MUST be lightweight (re-read the lock state, re-apply the
  shares config only when a share's locked flag changed or a push is still
  pending, and withdraw or restore only the app routes whose lock state changed)
  so a failed post-lock/unlock re-apply cannot leave a locked dataset exported
  until a restart without re-running the full startup reconcile. The transient
  share `locked` flag MUST NOT be persisted. Verified by
  `datasets_delete` (confirm + GUID verification + post-destroy Secret
  deletion), `zfs_storage_safety::an_encrypted_subtree_destroy_reports_key_cleanup`,
  `server::zfs::tests::retry_bounded_retries_until_success`,
  `server::zfs::tests::bounded_inline_attempt_hands_off_when_it_times_out`,
  `server::zfs::tests::a_failed_shares_push_is_retried_by_the_next_tick`,
  `server::zfs::tests::a_startup_push_failure_without_a_lock_change_is_retried_by_the_next_tick`,
  `server::zfs::tests::an_unchanged_fail_closed_config_is_not_re_pushed_every_tick`,
  `server::zfs::tests::dropping_a_claimed_retry_slot_releases_it`,
  `server::zfs::tests::a_disarmed_guard_does_not_clear_another_owners_claim`,
  `server::zfs::tests::concurrent_retry_triggers_start_at_most_one_chain`,
  `server::zfs::tests::a_retry_running_while_triggered_coalesces_into_one_more_run`,
  and the locked-path tests
  `dataset_encryption::tests::a_locked_dataset_matches_its_mountpoint_and_descendants_only`,
  `dataset_encryption::tests::a_nested_encryption_root_wins_over_its_parent`,
  `dataset_encryption::tests::an_unlocked_nested_root_is_not_shadowed_by_its_locked_parent`,
  `dataset_encryption::tests::a_locked_dataset_without_a_mountpoint_uses_the_platform_convention`,
  `shares::tests::a_share_on_a_locked_dataset_is_skipped_and_restored_on_unlock`,
  `shares::tests::a_share_below_a_locked_dataset_is_skipped_and_prefix_siblings_are_not`,
  `shares::tests::the_transient_locked_flag_is_never_persisted`,
  `shares::tests::locked_state_differs_only_when_a_flag_would_move`,
  `shares::tests::a_failed_read_withdraws_only_shares_under_a_known_encrypted_dataset`,
  `shares::tests::a_cold_start_read_failure_withdraws_every_share`,
  `shares::tests::a_read_that_omits_a_dataset_keeps_the_fail_closed_basis`,
  `shares::tests::a_read_prunes_a_remembered_dataset_only_when_it_proves_it_plain_or_gone`,
  `shares::tests::a_failed_push_keeps_the_apply_pending_until_acknowledged`,
  `share_apply_failure::a_first_apply_withdraws_every_share_when_the_dataset_read_fails`,
  `share_apply_failure::a_later_dataset_read_failure_withdraws_shares_under_encrypted_datasets`,
  `share_apply_failure::a_cold_start_read_failure_withdraws_every_share`,
  `apps::dataset_layout_tests::an_attachment_on_a_locked_dataset_is_refused`,
  `apps::dataset_layout_tests::an_attachment_below_a_locked_dataset_is_refused_but_a_prefix_sibling_is_not`,
  `apps::dataset_layout_tests::attachment_preflight_fails_closed_when_the_agent_is_unavailable`,
  `apps::route_lock_tests::apply_route_fails_closed_when_the_state_is_unknown`,
  `apps::route_lock_tests::an_unknown_lock_state_is_reported_as_locked_in_the_view`,
  `apps::route_lock_tests::the_key_state_tick_only_writes_routes_whose_state_changed`
  and
  `apps::route_lock_tests::the_key_state_tick_withdraws_when_the_state_is_unknown`.
- **FR-ENC-10** — Key lifecycle: the owner MUST be able to rotate an
  encryption root's key with `zfs change-key` (raw→passphrase and back) through
  `POST /api/datasets/change-key`. A raw target key is minted by the API into
  the dataset's `naslos-keys` Secret; a passphrase target is supplied once,
  fed to `zfs change-key` on stdin, and leaves no Secret. Rotation MUST refuse
  a non-root dataset, a locked dataset, and a missing/mismatched target key
  material. The whole status→stage→`zfs change-key`→promote sequence for a
  root MUST be serialized so concurrent rotations cannot desynchronise the
  Secret from ZFS. The raw-key Secret MUST be updated so a crash during
  rotation is recoverable: the new key is staged beside the old (`data.keyNext`)
  before `zfs change-key` runs and promoted only after it succeeds. Because
  `zfs change-key` may apply the new key even when the call errors or times out,
  a failed rotation MUST keep BOTH keys (`data.key` + `data.keyNext`) rather than
  restore/delete one it cannot prove is unused; a later unlock reconciles by
  trying `data.key` then `data.keyNext` and promoting the one ZFS accepts, and a
  rotation MUST refuse to restage over an unreconciled `data.keyNext` until the
  dataset is locked+unlocked. Key material MUST NOT appear in any normal API
  response, log or error, and the passphrase path MUST NOT persist it. The
  system-config export MUST refuse to claim it is a full restore: it reports
  `fullRestore: false` and names the out-of-band `backupGaps` (encrypted
  dataset keys included). Key backup is the documented Secret-backup step, not
  a plaintext export. Verified by `change_key_to_passphrase_feeds_stdin_and_never_argv`,
  `change_key_to_raw_uses_a_tmpfs_keyfile_and_removes_it`,
  `change_key_refuses_a_locked_dataset`,
  `change_key_refuses_a_child_that_inherits_the_root_key`,
  `staged_rotation_secret_keeps_both_keys_and_never_claims_a_full_restore`,
  `candidates_return_the_current_key_then_a_staged_next_key` (API),
  `change_key_to_passphrase_forwards_exactly_once`,
  `a_passphrase_sent_with_a_raw_rotation_is_refused_before_the_agent`,
  `a_passphrase_rotation_without_a_passphrase_is_refused_before_the_agent`,
  `change_key_rejects_an_unknown_keyformat_before_the_agent`,
  `unlock_reconciles_a_crashed_rotation_and_promotes_the_staged_key`,
  `rotation_refuses_an_unreconciled_staged_key`,
  `a_failed_rotation_is_reconciled_by_lock_then_unlock_and_retried`,
  `passphrase_lock_then_unlock_clears_a_stale_staged_key_and_unblocks_a_raw_rotation`,
  `a_failed_stale_secret_delete_after_passphrase_rotation_is_a_502`, and the
  `config_export_requires_an_admin_and_emits_the_versioned_shape` refusal
  assertions. Unlock MUST classify the key format from the encryption root, not
  the requested child, verified by
  `unlocking_a_child_of_a_passphrase_root_uses_the_root_format`.
- **FR-ENC-11** — The documentation MUST state the threat model: ZFS native
  encryption protects data at rest on stolen media and raw backups, not against
  a compromised node, agent, API, Secret/etcd reader, or an unlocked dataset;
  Buddy remains the zero-knowledge path. `docs/dataset-encryption.md` is that
  document (verified by review; no Rust test).
### 3.1.3 Block storage — NVMe-oF TCP (`FR-NVME`)

**Status: post-1.0 design spike only (2026-11-21); re-scoped for 1.0 under
VER-5(b).** No target, API route, chart object, or test exists in this tree.
These requirements reserve stable IDs and define the bar for a future
implementation. Because this feature is not part of the 1.0 release, each
requirement below is re-scoped in place from MUST to **SHOULD/MAY (post-1.0)**
with the rationale that the spike is design-only and the go/no-go decision is
deferred; the original technical bar is preserved. The evidence and the
go/no-go decision are in [nvmeof.md](nvmeof.md). The `T-NVME-*` references name
the validation items in that document's
[validation plan](nvmeof.md#13-validation-plan); they are planned checks, not
executable tests.

- **FR-NVME-01** — *(Post-1.0, SHOULD; re-scoped from MUST under VER-5(b):
  design spike only, not in the 1.0 release.)* An NVMe-oF TCP export SHOULD be
  offered only when the pinned Talos node exposes `nvmet`, `nvmet-tcp`,
  configfs, and target-side DH-HMAC-CHAP, and a capability endpoint SHOULD
  report each capability (module, configfs, authentication, TLS) with a
  reason. An unsupported node SHOULD fail closed: no listener and no partial
  export. The supported initiator scope SHOULD be documented as Linux kernels
  with `nvme-tcp`; VMware ESXi and production Windows initiators SHOULD NOT be
  claimed (the kernel target does not implement the fused-command path ESXi
  requires, and the native Windows initiator was preview-only at spike time).
  *(post-1.0; planned tests: `T-NVME-01`, `T-NVME-10`)*
- **FR-NVME-02** — *(Post-1.0, SHOULD; re-scoped from MUST under VER-5(b):
  design spike only, not in the 1.0 release.)* Every namespace SHOULD be
  backed by a ZFS zvol created through the agent, with `volmode=dev`, a
  validated `volblocksize`, `refreservation=none` unless thick provisioning is
  explicitly selected, and a stable `/dev/zvol/<pool>/<zvol>` path. The
  supervisor SHOULD resolve and verify that the path is a block device and a
  zvol under an allowed pool before enabling it; it SHOULD NOT accept a raw
  disk, file, partition, mounted volume, or arbitrary device path. v1 SHOULD
  expose exactly one namespace per subsystem; multi-namespace subsystems are a
  future extension. *(post-1.0; planned tests: `T-NVME-02`, `T-NVME-10`)*
- **FR-NVME-03** — *(Post-1.0, SHOULD; re-scoped from MUST under VER-5(b):
  design spike only, not in the 1.0 release.)* Export records (name,
  pool/zvol, NQN, host NQNs, listener address/port, authentication mode,
  enabled state) SHOULD be validated and persisted by the API, which SHOULD
  push the full desired state to a dedicated supervisor. The supervisor SHOULD
  reconcile configfs idempotently on startup and on change, adopt an existing
  tree after its own restart, and build every path from validated components
  only (no shell, no user-controlled path interpolation). State SHOULD be
  derived live from the kernel/supervisor, never invented. *(post-1.0; planned
  tests: `T-NVME-04`, `T-NVME-10`)*
- **FR-NVME-04** — *(Post-1.0, SHOULD; re-scoped from MUST under VER-5(b):
  design spike only, not in the 1.0 release.)* `attr_allow_any_host` SHOULD be
  0. Every subsystem SHOULD have at least one allowed host NQN, and discovery
  SHOULD be filtered to the caller's allowed subsystems. DH-HMAC-CHAP SHOULD
  be supported for Linux initiators (host key, optional controller key,
  negotiated hash and FFDHE group). CHAP secrets SHOULD live in a Kubernetes
  Secret, never in values, logs, API responses, or error strings, and rotation
  SHOULD require a reconnect. TLS SHOULD NOT be claimed unless the pinned
  kernel implements it and the operator enables it; when it is absent, the
  docs SHOULD state that data is cleartext on the wire. *(post-1.0; planned
  tests: `T-NVME-03`, `T-NVME-10`)*
- **FR-NVME-05** — *(Post-1.0, SHOULD; re-scoped from MUST under VER-5(b):
  design spike only, not in the 1.0 release.)* The target SHOULD run in the
  node's network namespace (`hostNetwork`), bind one concrete configured IPv4
  address on 4420/tcp (no wildcard/`0.0.0.0` advertisement), and SHOULD NOT be
  exposed through Traefik/Ingress or a public route. A node-level firewall or
  host policy SHOULD restrict 4420 to configured initiator CIDRs; a pod
  NetworkPolicy alone is insufficient for host-network pods. An address change
  or loss SHOULD stop new connections and require an explicit rebind; a stale
  listener SHOULD NOT survive. *(post-1.0; planned tests: `T-NVME-05`,
  `T-NVME-09`)*
- **FR-NVME-06** — *(Post-1.0, SHOULD; re-scoped from MUST under VER-5(b):
  design spike only, not in the 1.0 release.)* The system SHOULD refuse to
  export a zvol that is mounted or otherwise in use, and SHOULD refuse zvol
  delete/resize/rollback and pool export/destroy while a namespace is enabled
  or a controller is connected. Tearing down a live subsystem SHOULD require
  an explicit disconnect, or a separate force path with a written warning.
  Snapshotting a live exported zvol is crash-consistent; restore SHOULD
  require a disconnect. The UI/docs SHOULD state that formatting the exported
  device on the initiator destroys the zvol. *(post-1.0; planned tests:
  `T-NVME-02`, `T-NVME-06`)*
- **FR-NVME-07** — *(Post-1.0, SHOULD; re-scoped from MUST under VER-5(b):
  design spike only, not in the 1.0 release.)* The API/UI SHOULD expose,
  read-only: export and namespace state, NQN, backing zvol and size, listener
  address/port, configured hosts (never secrets), pool free space and
  thin-provisioning usage, and controller or namespace errors the kernel
  exposes. If the kernel does not expose connected-host identity, the API
  SHOULD report it as unknown rather than fabricate it. Events SHOULD cover
  controller loss, namespace I/O errors, pool-full/thin-space warnings, and
  reconcile failures. *(post-1.0; planned tests: `T-NVME-05`, `T-NVME-06`)*
- **FR-NVME-08** — *(Post-1.0, SHOULD; re-scoped from MUST under VER-5(b):
  design spike only, not in the 1.0 release.)* The target SHOULD NOT advertise
  a maximum data transfer size it cannot honor. If the pinned kernel
  advertises an unlimited MDTS while enforcing a smaller transport limit, the
  feature SHOULD be blocked, or SHOULD require a proven initiator-side cap and
  document it; large-I/O tests (8/16/32 MiB) SHOULD pass with zero I/O errors
  before enablement. A documented benchmark matrix (local zvol vs remote,
  4K/1M, QD1/32, 1/4 jobs, MTU 1500/9000) and agreed throughput/latency
  thresholds SHOULD pass before any release claim. *(post-1.0; planned test:
  `T-NVME-07`)*
- **FR-NVME-09** — *(Post-1.0, SHOULD; re-scoped from MUST under VER-5(b):
  design spike only, not in the 1.0 release.)* `nvmet` and `nvmet-tcp` SHOULD
  be loaded through the declarative Talos machine-config install path
  (`KernelModuleConfig` in both the node overlay and the installer template
  where the pinned Talos provides it; the deprecated
  `.machine.kernel.modules` form is acceptable only where the pinned Talos
  requires it). There SHOULD be no custom kernel, kernel-module extension, or
  runtime `modprobe` from a pod. The feature SHOULD be off by default, use a
  `Recreate` supervisor, re-apply configfs after reboot, preserve zvol data
  across disable/re-enable, and be provable with `make -n install-vm` and
  `helm template` on both values profiles. Uninstall SHOULD stop the target
  before modules can be unloaded and SHOULD NOT delete zvols. *(post-1.0;
  planned tests: `T-NVME-08`, `T-NVME-09`)*
- **FR-NVME-10** — *(Post-1.0, SHOULD; re-scoped from MUST under VER-5(b):
  design spike only, not in the 1.0 release.)* A future privileged container
  or system extension SHOULD pass a security review covering: command
  construction (no shell; validated NQN/NSID/port/path), egress (none), host
  mounts (`/dev` only; configfs mounted read-write inside the pod), secrets
  (Secret file, 0600, never logged/returned), device-path allowlist (zvols
  under allowed pools, never the system disk), configfs global-state blast
  radius, kernel CVE/patch cadence, and a documented recovery for a bad
  host-firewall rule. The review SHOULD be signed off before enablement; a
  system extension is not approved by this spike. *(post-1.0; planned test:
  `T-NVME-10`)*

### 3.1.4 Block volumes — ZFS zvol (`FR-ZVOL`)

- **FR-ZVOL-01** — The system MUST create, list, resize and destroy ZFS
  zvols end to end through the API and the privileged agent. Creation MUST run
  `zfs create -p -V <validated size>`, resize MUST run
  `zfs set volsize=<validated size>`, and a zvol name MUST pass the same strict
  per-component validation as a new dataset. Listing MUST report `volsize`,
  exact `volsizeBytes`, `volblocksize`, compression, used, avail and refer.
  The dataset routes MUST keep their existing behavior. *(rust/agent/tests/
  zvol.rs: `create_zvol_command_line_sorts_options`,
  `resize_zvol_grows_with_a_validated_size`,
  `destroy_zvol_checks_type_then_destroys`; rust/api/tests/zfs_agent.rs:
  `zvol_create_sends_the_validated_full_name_and_options`,
  `zvol_list_passes_the_pool_filter`,
  `zvol_resize_validates_and_forwards_the_name`,
  `zvol_delete_requires_confirmation_matching_the_name`)*
- **FR-ZVOL-02** — The zvol property surface MUST be limited to
  `volblocksize` (a power of two from 512 bytes to 16 MiB) and `compression`
  (the shared dataset allow-list). A dataset-only option (`quota`,
  `recordsize`, `atime`, `copies`, `readonly`, `mountpoint`) MUST be refused on
  the zvol path, and a zvol-only option (`volsize`, `volblocksize`, `volmode`)
  MUST be refused on the dataset path. Options MUST be passed as discrete argv
  elements; the agent MUST NOT build a shell command string. *(rust/agent/tests/
  zvol.rs: `create_zvol_refusals`; rust/agent/src/zfs/zvol.rs:
  `zvol_options_split_dataset_and_zvol_surfaces`; rust/api/tests/zfs_agent.rs:
  `zvol_create_rejects_dataset_options_and_bad_sizes_before_the_agent`)*
- **FR-ZVOL-03** — Destroying a zvol MUST require `confirm` equal to its full
  `<pool>/<name>` and MUST first verify that the path is a `type=volume` (so a
  same-named filesystem is never destroyed). Deleting or resizing a zvol that
  is in use MUST be refused: the agent MUST check the mounted device, sysfs
  holders and visible host/agent `/proc/<pid>/fd` openers, and MUST map a ZFS
  `volume is busy` error to the same refusal. A busy destroy MUST NOT be
  retried with a forced unmount, and resize MUST reject a shrink. *(rust/agent/
  tests/zvol.rs: `create_zvol_refusals`, `resize_refuses_a_shrink_or_a_non_zvol`,
  `resize_and_destroy_refuse_an_in_use_zvol`,
  `destroy_refuses_a_filesystem_and_a_busy_volume`,
  `in_use_detection_covers_mounts_holders_and_open_files`; rust/api/tests/
  zfs_agent.rs: `zvol_refusals_from_the_agent_are_forwarded`)*
- **FR-ZVOL-04** — A zvol management UI MUST live on the pool page (Pools →
  zvols) and list the pool's zvols, create one (name, size and the
  `volblocksize`/`compression` surface), resize one (growth only), and destroy
  one only after the operator types the full `<pool>/<name>` as confirmation.
  *(ui/tests/zvols.spec.ts: create → resize → typed-confirm destroy, plus the
  API validation refusals)* An iSCSI target export is not part of the 1.0
  release (MAY be added post-1.0; re-scoped under VER-5(b) because the spike
  is design-only and the go/no-go decision is deferred); the iSCSI spike,
  privilege/network review and go/no-go gates are in [iscsi.md](iscsi.md).

### 3.1.5 Local replication and cloud backup (`FR-REP`)

Local replication copies a ZFS dataset to another dataset on the **same node**
through the agent's streaming `zfs send`/`zfs receive`. Cloud backup
(FR-REP-11/12/13) streams the same `zfs send` output into an S3-compatible
bucket as separately sealed chunks plus a signed manifest. Remote replication,
rsync and provider **file sync** are post-1.0 features (MAY; re-scoped under
VER-5(b) and kept below in place for tracking).

- **FR-REP-01** — A local replication MUST run as a server-owned async job:
  `POST /api/replication/send` validates, enqueues and answers `202 {jobId}`
  immediately, and the transfer continues when the client disconnects.
  `GET /api/replication/jobs` MUST list running plus recently finished jobs,
  `GET /api/replication/jobs/{id}` MUST return one job (404 when unknown), and
  `DELETE /api/replication/jobs/{id}` MUST abort a running job and report it as
  `cancelled` (409 when it already finished). Jobs are in memory and are not
  persisted across an API restart. *(tests:
  `replication::a_full_replication_job_snapshots_streams_and_finishes`,
  `replication::a_second_job_for_the_destination_conflicts_and_cancels`,
  `replication::jobs_are_listed_and_unknown_ids_are_404`)*
- **FR-REP-02** — The request body MUST be
  `{source, destination, snapshot?, recursive?, pruneKeep?}`. Both dataset paths
  MUST pass the existing dataset validator; an identical pair, or either path
  nested inside the other, MUST be refused. The source MUST already exist. For
  an unencrypted source the destination MUST already exist (an exact agent
  dataset-list match; replication MUST NOT create the destination implicitly);
  for an encrypted source the destination MUST NOT exist on the first raw send
  and is created by the receive (FR-ENC-07), while later runs target that
  existing replica. `snapshot` when supplied MUST exist on the source and pass
  the snapshot-name validator, and `pruneKeep` MUST be at most 1000. No
  arbitrary ZFS property or free-form argument is accepted. *(tests:
  `replication::invalid_pairs_and_missing_datasets_are_refused`,
  `replication::send_needs_the_agent_and_valid_input`,
  `zfs::tests::snapshot_names_cannot_become_flags_or_paths`)*
- **FR-REP-03** — Without `snapshot`, the job MUST create a replication-owned
  source snapshot named `naslos-rep-<pair token>-<UTC timestamp>-<random>`
  (recursive when `recursive` is true). The job MUST choose the newest snapshot
  GUID present on both source and destination as the incremental base, never a
  snapshot name, so a copy renamed on either side still matches; without a
  common GUID it MUST send a full stream. The stream MUST be piped from the
  agent's `zfs send` endpoint into its `zfs receive` endpoint without buffering
  the dataset in API memory, and `recursive` MUST use `zfs send -r` (descendants without property propagation, so the source mountpoint cannot shadow the same-node replica). An encrypted
  source MUST be sent raw (`zfs send -w`) and the result MUST report `raw`; the
  destination is created by the first raw stream (FR-ENC-07). Plain dataset
  encryption itself is implemented for create/unlock/lock (P0-3).
  *(tests: `replication::planner_matches_by_guid_not_name`,
  `replication::a_full_replication_job_snapshots_streams_and_finishes`,
  `replication::a_common_guid_makes_the_send_incremental`,
  `zfs_backup::send_command_line_recursive_replication_stream`,
  `zfs_backup::snapshot_listing_is_recursive_only_when_requested`)*
- **FR-REP-04** — Receive safety: every receive MUST run as
  `zfs receive -u -x mountpoint -x canmount -x sharenfs -x sharesmb` so the
  stream cannot choose the host mount layout, and the API MUST set a
  server-chosen mountpoint (`/var/mnt/<pool>/…`) after a successful receive.
  A recursive receive MUST mount the received tree (the root and its
  children, scoped to the received hierarchy — never a blind
  `zfs mount -a`), and a receive whose mount fails MUST fail the
  replication/restore job with the mount error surfaced, never report
  success with unmounted children.
  An incremental receive MUST NOT use `zfs receive -F`; a forced (`-F`) receive
  MUST require explicit confirmation and MUST be refused when the destination
  holds any snapshot Naslos did not create or any child dataset. A raw receive
  MUST never use `-F`; it MUST load the replicated key before finalizing the
  mount, and a failed key load MUST keep the received data while failing the
  job with the error. A full stream
  replaces the destination dataset's contents, so the destination is a replica
  target: the full send MUST be refused when the destination holds any snapshot
  not carrying this pair's replication prefix, or any child dataset. A user
  snapshot on the destination MUST NEVER be destroyed by replication; the API
  documentation MUST state that a full send replaces the destination's data.
  *(tests: `zfs_safety::receive_drops_stream_mount_properties_and_defers_mounting`,
  `zfs_safety::forced_receive_refuses_a_foreign_snapshot`,
  `zfs_safety::finalize_receive_sets_the_server_mountpoint`,
  `http_contract::a_forced_receive_requires_confirmation`,
  `zfs_storage_safety::a_forced_receive_forwards_the_confirmation_query`,
  `replication::a_full_send_refuses_foreign_snapshots_and_child_datasets`,
  `replication::a_destination_that_already_has_the_target_is_up_to_date`)*
- **FR-REP-05** — Retention (`pruneKeep`, 0 = keep all) MUST destroy only
  destination snapshots whose names start with this pair's replication prefix,
  keeping the newest N per dataset; user snapshots and another pair's replica
  MUST be left alone. Source snapshots created by replication are not pruned in
  this slice and remain available to the operator's snapshot policy. *(tests:
  `replication::retention_destroys_only_replication_owned_snapshots`,
  `replication::retention_keeps_the_newest_own_snapshots_per_dataset`)*
- **FR-REP-06** — A job MUST report `state`
  (`running|succeeded|failed|cancelled`), source, destination, target snapshot,
  `recursive`, `raw`, `pruneKeep`, `startedAt`/`finishedAt`, live and estimated
  bytes, `incremental`, and on success a `result` with the base snapshot/GUID,
  target GUID, byte count, pruned count and duration. A second job writing the
  same destination (or a nested destination) MUST be refused with `409` while
  one runs. *(tests:
  `replication::a_full_replication_job_snapshots_streams_and_finishes`,
  `replication::a_second_job_for_the_destination_conflicts_and_cancels`)*
- **FR-REP-07** — *(Post-1.0, MAY; re-scoped under VER-5(b): remote
  replication is not part of 1.0, where Buddy covers remote peer backup and
  cloud backup covers object storage.)* Remote replication (another node or a
  standalone receiver), including auto-resume of an interrupted transfer and
  remote encrypted replication, MAY be added post-1.0.
- **FR-REP-08** — *(Post-1.0, MAY; re-scoped under VER-5(b): not part of the
  1.0 backup story.)* rsync-over-SSH tasks (pull/push) MAY be added post-1.0.
- **FR-REP-09** — ZFS-stream backup to S3-compatible object storage (Backblaze
  B2, Amazon S3, Cloudflare R2, MinIO and compatible gateways) is implemented
  as FR-REP-11/12/13. It is **not** a file/data sync: rsync-style file
  synchronization and provider-native (non-ZFS) backup APIs are out of scope
  for 1.0 (MAY be added post-1.0 under VER-5(b)).
  Buddy remains the zero-knowledge path with no cloud credential.
- **FR-REP-11** — Cloud destinations and jobs. Destinations are declarative
  records (endpoint, region, bucket, prefix, path style, HTTPS policy) whose
  static credentials live only in a Secret in the dataset-key namespace
  (`naslos-cloud-cred-<id>`, labelled `app.kubernetes.io/managed-by=naslos-api`;
  an operator Secret must be named `naslos-cloud-*`). Responses and the config
  export expose only `hasAccessKey`/`hasSecretKey`/`hasSessionToken`; a Secret
  Naslos created is deleted only when `credentialsManaged` is set and the
  managed-by label is present. `POST /api/cloud/send`,
  `POST /api/cloud/restore` and `POST /api/cloud/verify` MUST enqueue async,
  cancellable jobs behind one `(destination, source)` exclusion (restore also
  excludes its target dataset) and answer `202 {jobId,status:"started"}`
  (`409` conflict, `412` missing identity/credentials/key, `503` subsystem
  unavailable). Jobs keep live progress and the newest 20 finished entries;
  `DELETE` requests cooperative cancellation (`409` when already finished).
  A send snapshots the dataset as `naslos-cloud-<token>-<UTC>` (one token per
  destination), uses raw `zfs send -w` for an encrypted source and refuses
  anything that would stream plaintext. `forceFull` discards an interrupted
  resume link (state and its snapshot) and starts a new full; a deterministic
  preflight cap rejection also abandons the link, while an estimate
  RPC/transport error keeps the resume state for a retry. *(tests:
  `cloud::jobs::tests::a_second_send_for_the_same_pair_is_refused_but_a_different_pair_is_not`,
  `cloud::jobs::tests::cancel_is_final_and_unknown_ids_are_reported_separately`,
  `cloud::send::tests::the_manifest_preflight_refuses_a_stream_above_the_cap`,
  `cloud::tests::the_snapshot_name_uses_the_per_destination_token`)*
- **FR-REP-12** — Cloud object format and safety. The bucket stores only sealed
  chunks and signed manifests under
  `<prefix>/<source>/lineages/<lineage>/links/<sequence>-<chain>/`; chunk keys
  are `chunks/<index>-g<generation>.nbc`, and the manifest is
  `manifest.json`. The chunk seal, DEK wrapping, stream prefix and manifest
  canonicalization are shared with Buddy; the manifest signature is
  domain-separated (`NCLOUD1|`) and is not bound to the destination id, so a
  chain re-added on a fresh NAS still verifies. A publish MUST be last and
  MUST NOT expose plaintext. Uploads use `If-None-Match: *` when the `/test`
  probe proves the bucket supports it; otherwise a HEAD plus byte-for-byte GET
  comparison (an ETag is not a portable digest) guards every write. Resume
  uses a transient state file plus an append-only JSON-lines ledger (one fsynced
  record per chunk, torn final line ignored, compacted when the manifest
  publishes) keyed by generation and SHA-256, never an object listing alone. The
  link sequence is monotonic per source: a new/absent local anchor is seeded
  from the highest signed sequence in the bucket, so a re-created destination
  cannot reuse a link path. The endpoint is vetted at connect
  time (custom resolver, no redirects, no proxy): public endpoints must be
  HTTPS on 443; RFC1918 endpoints require `cloudPrivateEndpoints`; the pod and
  service CIDRs, the node IP, loopback, link-local/metadata, CGNAT and ULA are
  always refused. `allowInsecureHttp` permits plaintext only for an allowlisted
  private endpoint, and its acknowledgement is audited. *(tests:
  `cloud::store::tests::the_key_layout_is_the_documented_lineage_link_path`,
  `cloud::store::tests::resume_requires_the_same_snapshots_guids_and_raw_flag`,
  `cloud::net::tests::metadata_loopback_cgnat_and_ula_are_always_refused`,
  `cloud::net::tests::private_addresses_need_an_exact_cidr_and_port_match`,
  `cloud::net::tests::the_node_ip_and_cluster_cidrs_win_over_a_broad_allowlist`,
  `cloud::tests::cloud_manifests_are_domain_separated_from_buddy`,
  `cloud::tests::the_response_view_never_carries_a_secret_or_its_name`)*
- **FR-REP-13** — Cloud restore, verify, retention and schedules. Restore only
  creates a **new** dataset (an existing target is `409`); it walks the signed
  GUID chain, LISTs every chunk before the first receive, streams each link
  once (no Buddy-style double download), asserts the target GUID after every
  receive, and needs a dataset key for a raw chain (the local Secret, or the
  write-only `keyHex`; the replica key Secret is create-only). An explicit
  `chain` restores/verifies an older point; the anti-withholding anchor guard
  applies only to the implicit newest point. A failure destroys the partial
  dataset unless `keepPartial` is set; `keepPartial` keeps only fully applied
  links (a failed first full leaves no dataset), the job error says how many,
  and the replica Secret is deleted only after a post-destroy listing proves the
  dataset absent (a listing error keeps the key). Verify has
  `structure` (LIST + manifests + DEK unwrap, no egress) and `content`
  (download, decrypt, SHA-256) modes and reports every missing and corrupt
  index. Retention deletes whole lineages (manifest before chunks, newest link
  first) keeping `keepLineages` (default 2) and never deletes a lineage without
  a newer published full; it also sweeps unreferenced chunks older than 24 h.
  Local per-destination snapshots are pruned with the local replication
  planner. Schedules fan one dataset out to one or more destinations and record
  `destinationResults` (`ok` | `failed: <category>`); a scheduled run emits
  `backup_success`/`backup_failure` with the `cloud` tag and an audit record.
  Config export/import carries `cloudDestinations`/`cloudSchedules` without
  credentials or the Secret name and reports `requiresCredentials`. *(tests:
  `cloud::restore::tests::the_preflight_reports_every_missing_and_bad_index`,
  `cloud::store::tests::retention_keeps_whole_newest_lineages_and_deletes_newest_link_first`,
  `cloud::store::tests::retention_only_deletes_a_lineage_with_a_newer_full`,
  `cloud::schedules::tests::per_destination_results_record_the_category`,
  `server::zfs::tests::a_running_cloud_send_blocks_destroying_its_source`,
  `server::system::tests::reboot_refuses_while_a_cloud_job_is_running`,
  `server::config_export::tests::secret_material_is_never_exported`)*
- **FR-REP-10** — A replication UI MUST be available at `/replication`: it
  creates a pair from two existing datasets (an identical or nested pair is
  refused in the browser before any request), shows running jobs with live
  progress and a cancel action, and keeps the last finished jobs with their
  result, retention warnings and errors. Jobs are visibly described as
  in-memory, so the list may be empty after an API restart. When the selected
  source is encrypted the destination becomes a free `<pool>/<name>` path (the
  first run creates it) and the dialog MUST state that the send is raw with the
  source key. *(ui/tests/replication.spec.ts: pair validation, a job reaching
  `succeeded`, the history result, the encrypted-source path; the API refusals
  are covered by the Rust tests above)*

### 3.1.6 Per-user and per-group quotas (`FR-QUO`)

The Talos host and the privileged agent have **no NSS/LDAP name resolution**.
A per-user/per-group quota MUST therefore be set and read by numeric POSIX id,
never by name: the agent runs only
`zfs set userquota@<uid>=<bytes> <dataset>`,
`zfs set groupquota@<gid>=<bytes> <dataset>`, and reads
`zfs userspace -Hp -n -o type,name,used,quota <dataset>` /
`zfs groupspace …`. The API, which has the directory, resolves LDAP names to
`uidNumber`/the node's stable per-name gid and back for display.

- **FR-QUO-01** — The agent MUST set and clear a per-user quota with
  `zfs set userquota@<uid>=<bytes>` and a per-group quota with
  `zfs set groupquota@<gid>=<bytes>` (clear = `none`). The property (including
  `@<id>=<value>`) MUST be one argv element and the dataset another; no shell
  string is built. The dataset MUST pass the same path validation as every
  other dataset operation and the id MUST be numeric. *(rust/agent/tests/
  zfs_quota.rs: `setting_a_user_quota_is_one_property_argv_element`,
  `setting_a_group_quota_uses_groupquota`, `clearing_a_quota_sets_none`,
  `quota_operations_refuse_an_invalid_dataset_name`; rust/agent/src/zfs/
  quota.rs: `property_values_are_numeric_and_discrete`)*
- **FR-QUO-02** — The agent MUST report per-id usage and quota from
  `zfs userspace`/`groupspace -Hp -n`, parsing numeric ids and treating `-` as
  "no quota". A malformed line MUST be skipped rather than failing the listing,
  and a missing dataset MUST be a validation error (`400`). *(rust/agent/src/
  zfs/quota.rs: `parses_userspace_output_with_numeric_ids`,
  `parses_without_a_type_column_and_skips_garbage`,
  `duplicate_ids_collapse_to_the_largest_usage_and_quota`; rust/agent/tests/
  zfs_quota.rs: `reading_quotas_runs_userspace_then_groupspace`,
  `a_missing_dataset_is_a_validation_error`)*
- **FR-QUO-03** — A quota MUST NOT target root (id `0`) or an id in the node's
  system range (below `1000`). The API MUST additionally refuse an id that is
  not a current directory identity (so a quota cannot be parked on an arbitrary
  uid/gid), while clearing MUST still accept a numeric id the directory no
  longer has. *(rust/agent/src/zfs/quota.rs: `quota_ids_are_validated`; rust/
  agent/tests/zfs_quota.rs:
  `quota_operations_refuse_root_and_system_ids_without_a_command`; rust/api/src/
  server/quotas.rs: `quota_ids_refuse_root_and_the_system_range`)*
- **FR-QUO-04** — `GET /api/datasets/quotas?dataset=` MUST list both spaces,
  resolving each numeric id to its directory name (with `known:false` and a
  placeholder for an id the directory no longer has) and rendering human sizes.
  `PUT /api/datasets/quotas` MUST accept
  `{dataset, kind: "user"|"group", name|id, size}` with a human size, and
  `DELETE /api/datasets/quotas?dataset=` MUST accept `&kind=&name=` or
  `&kind=&id=`. All MUST be owner-gated and audited like the other dataset
  routes, and MUST refuse a zvol (`409`). *(rust/api/tests/zfs_quotas.rs:
  `a_bad_dataset_name_is_refused_before_the_agent`,
  `a_zvol_cannot_take_a_per_user_quota`,
  `kind_and_size_are_validated_before_the_directory_is_read`,
  `delete_requires_a_kind_and_an_identity`; rust/api/src/server/quotas.rs:
  `sizes_parse_to_exact_bytes`, `sizes_refuse_zero_fractions_and_junk`,
  `names_resolve_case_insensitively`,
  `ids_map_back_to_names_and_stale_ids_stay_visible`; rust/identity/src/
  quotas.rs: `parses_uid_and_uid_number_pairs`,
  `skips_entries_missing_a_number_or_with_junk`)*
- **FR-QUO-05** — The pool page MUST offer per-user/per-group quotas for a
  dataset: list usage and quota with human sizes, set a quota for a directory
  user or group, and clear one. **[IMPLEMENTED]** —
  `ui/src/lib/components/pools/DatasetQuotasModal.svelte` on the pool page,
  backed by the FR-QUO-04 API. The Playwright coverage row is still absent
  from the live suite and is tracked in §7 (not a requirement gap).
- **FR-QUO-06** — Setting or clearing a quota MUST be serialized with the
  dataset's other mutations and MUST NOT modify `quota` (the dataset-level
  property, FR-STO-07) or any other ZFS property.
- **FR-QUO-07** — Object-count quotas (`userobjquota`/`groupobjquota`) are out
  of scope for 1.0 (MAY be added post-1.0 under VER-5(b): 1.0 exposes only
  byte quotas per FR-QUO-04).

### 3.1.7 Guided storage setup (`FR-SETUP`)

D10 (easy mode, `FR-EASY`) only composes and hides UI; the API and RBAC are
unchanged. D11 (roadmap decision 11, `FR-EASY`) seeds the wizard from state and
allows the destructive storage step only while no active pool exists.

- **FR-SETUP-01** — `POST /api/setup/plan` MUST be admin-only and read-only.
  It MUST group eligible free whole disks by media kind (HDD versus SSD/NVMe,
  never mixed in a group, vdev or plan; an empty/unknown kind is treated as
  unknown, never assumed HDD) and by similar size (the larger disk within 10%
  of the group's smallest), offer `most-space`, `balanced` and
  `most-protection` plans, report usable bytes and tolerated failures per pool,
  explain every unassigned disk (system disk, pool member, importable pool
  member, ZFS label, unknown kind/size), warn about unsafe layouts (single
  disk, stripe/no redundancy, uneven sizes, erase-required data or start-fresh
  pool-member disks, mixed kinds), and list importable pools with the datasets
  (managed-dataset registry records under the pool's host path), shares, apps
  and VMs known from the API's records. Active pools MUST come from the strict
  agent listing (`GET /api/v1/pools?strict=true`), whose topology and member
  disks are derived from the `zpool status -L` config tree, while importable
  pools derive topology and member disks from the `zpool import` config tree
  with the same mirror/raidz1-3/single rules (auxiliary logs/special/cache/
  spares/dedup rows never determine topology, and mixed top-level data-vdev
  classes fail closed as unknown). A plan/apply MUST fail closed when the
  strict listing fails or any active pool has an empty/unknown member list or
  topology (`502` with the strict-listing reason). `?strict` MUST reject any
  value other than true/1/yes/false/0/no (`400`). Each plan and importable
  pool MUST carry a consent token. *(tests:
  `talos::tests::planner_groups_by_kind_and_never_mixes_hdd_with_ssd_or_nvme`,
  `talos::tests::planner_plan_math_covers_mirror_and_raidz_levels`,
  `talos::tests::planner_single_disk_plans_warn_about_no_redundancy`,
  `talos::tests::planner_groups_similar_sizes_and_separates_odd_disks`,
  `talos::tests::planner_explains_unassigned_disks`,
  `talos::tests::disk_kind_empty_is_unknown_not_hdd`,
  `setup_planner::plan_groups_kinds_and_sizes_and_lists_importable_contents`,
  `operations::tests::active_pool_topology_comes_from_the_status_config_tree`,
  `operations::tests::topology_fails_closed_on_mixed_vdev_classes_and_ignores_aux_groups`,
  `zfs_topology::active_pool_listing_reports_topology_for_pools_and_pools_strict`,
  `zfs_topology::importable_listing_reads_real_openzfs_import_output`,
  `zfs_topology::importable_listing_fails_closed_on_an_unresolved_alias`,
  `zfs_topology::importable_listing_reads_real_raidz_and_degraded_output`,
  `zfs_topology::importable_listing_ignores_aux_groups_in_real_output`,
  `zfs_topology::active_pool_status_l_reports_topology_and_members_from_real_output`,
  `zfs_topology::exported_pool_aliases_block_create_and_add`,
  `zfs_topology::draid_distributed_spare_label_does_not_fail_strict_or_import_lists`,
  `zfs_topology::whole_disk_aux_members_stay_in_importable_ownership`,
  `zfs_topology::pools_strict_rejects_a_pool_with_no_member_disks`,
  `zfs_topology::pools_strict_fails_on_a_status_error_while_pools_is_best_effort`,
  `setup_planner::strict_discovery_refuses_an_active_pool_with_no_readable_members`,
  `setup_planner::strict_listing_failure_is_502_and_list_pools_strict_sends_strict_true`,
  `http_contract::pools_get_strict_query_validation_and_status_failure`)*
- **FR-SETUP-02** — `POST /api/setup/apply` MUST be admin-only and audited and
  MUST run as a background job with polling (`GET /api/setup/jobs`,
  `GET /api/setup/jobs/{id}`) reporting ordered steps (derived from the
  preflight snapshot) and progress. It MUST reuse the existing pool create and
  pool import code paths and their disk guards (no new `zpool`/`zfs` code) and
  MUST require a keyed HMAC consent token binding the exact plan, pool names,
  topologies, disk serials/sizes, the sorted bound existing-pool set (names,
  topology and member disks), the start-fresh flag and an issue time that
  expires after 15 minutes. The HMAC key MUST be generated server-side and
  never returned or logged; a tampered, malformed or expired token MUST be
  `400`, and a changed plan, pool name, `startFresh` flag, disk set, or
  existing-pool set MUST be `409`. A failed audit write or a degraded log MUST
  refuse apply (`503`) without running a job. *(tests:
  `setup::tests::hmac_matches_rfc_4231_case_2`,
  `setup::tests::sign_and_verify_round_trip`,
  `setup::tests::changing_a_plan_pool_or_serial_changes_the_signature`,
  `setup::tests::tampering_or_a_different_key_is_rejected`,
  `setup::tests::an_expired_or_future_token_is_rejected`,
  `setup_planner::apply_create_runs_the_job_with_step_progress_and_uses_the_create_path`,
  `setup_planner::apply_refuses_a_changed_plan_serial_or_tampered_token`,
  `setup_planner::apply_is_audited_and_a_degraded_audit_log_refuses_it`,
  `setup_planner::two_group_create_apply_succeeds_without_erase_consent`,
  `setup_planner::two_pool_import_apply_succeeds`)*
- **FR-SETUP-03** — The wizard and apply MUST NEVER erase a disk without
  explicit consent that names that disk. A disk in the plan carrying data
  signatures MUST be refused with `409` unless `eraseConsent` contains that
  disk's **serial** (a device path MUST NOT satisfy it); a start-fresh plan
  MUST also require the serial for every plan disk that belongs to an existing
  pool even when no signature was discovered. The job's preflight MUST recheck
  the same condition before any destructive step and before each create. *(tests:
  `setup_planner::erase_consent_must_name_the_data_disk_by_serial`,
  `setup_planner::start_fresh_requires_erase_consent_for_in_pool_disks_even_without_signatures`,
  `talos::tests::planner_start_fresh_admits_active_pool_disks_but_not_importable_ones`)*
- **FR-SETUP-04** — A disk changed after planning MUST abort apply. If a disk
  in the token's plan is missing, changed serial or size, left the free set,
  or another disk appeared/plan topology changed, apply MUST answer `409` and
  the job preflight MUST fail. The job MUST re-run the plan/preflight after
  the optional drive-check window and immediately before every destroy,
  create or import step (erase-consent revalidation covers only pools not yet
  created by this job, so a valid multi-pool create is not blocked by the first
  pool's fresh `zfs_member` signatures), and the create/import helpers MUST
  revalidate each plan disk's device, serial and size against the consent
  payload immediately before calling the agent. *(tests:
  `setup_planner::apply_refuses_a_changed_plan_serial_or_tampered_token`,
  `setup_planner::import_refuses_a_changed_importable_pool`,
  `setup_planner::disk_change_during_drive_check_aborts_create_after_202`,
  `setup_planner::disk_change_during_drive_check_aborts_import_after_202`,
  `setup_planner::a_pool_appearing_during_drive_check_aborts_before_create`)*
- **FR-SETUP-05** — Existing pools MUST NEVER be touched unless the operator
  chose a start-fresh plan and supplied the exact typed confirmation
  `"start fresh"` (no whitespace/case normalisation). `startFresh:true`
  MUST require that confirmation even when no pool exists at prepare time, and
  the job MUST re-check it before destroying anything. The start-fresh token
  MUST bind the sorted existing-pool set and member disks; a pool appearing,
  vanishing or changing membership after planning MUST abort (`409` at apply or
  a failed preflight) and only the pools named in the token may be destroyed.
  A normal create apply MUST run only while no pool exists (D11) and MUST
  answer `409` when an active pool is present; the job preflight MUST fail if
  the pool set changes. After a started destroy, the create guard's ZFS-label
  allowance MUST be the intersection of the destroyed pools' member disks and
  the consented wipe devices; a consented free disk that gains a `zfs_member`
  label MUST still be refused. An import apply MAY run while pools exist, MUST
  NOT alter existing pools, and MUST refuse a pool that is already active
  (`409`). *(tests:
  `setup_planner::existing_pools_block_create_until_start_fresh_with_typed_confirmation`,
  `setup_planner::start_fresh_confirmation_is_required_even_with_no_existing_pools`,
  `setup_planner::start_fresh_token_is_409_when_a_pool_appeared_after_planning`,
  `setup_planner::start_fresh_refuses_a_free_consented_disk_that_gains_a_zfs_label`,
  `setup_planner::import_is_allowed_while_a_pool_exists_and_uses_the_import_path`,
  `setup_planner::start_fresh_destroys_multiple_bound_existing_pools`,
  `setup_planner::setup_routes_are_admin_only`)*
- **FR-SETUP-06** — Apply MUST support optional `checkDrives:true`, running
  SMART short tests through the existing self-test start path and self-test
  store before any create/import step. The log MUST be snapshotted before the
  start, `in_progress` MUST keep waiting, pre-existing same-hour entries MUST
  NOT be accepted as the new result, and the scheduler's START_GRACE MUST
  apply if no in-progress poll was observed. A failed or timed-out test MUST
  fail the job before any destructive step; a disk skipped because it is in
  standby MUST be recorded as skipped and MUST NOT block the apply. *(tests:
  `setup_planner::check_drives_failure_blocks_apply_and_standby_is_skipped`,
  `setup_planner::drive_check_timeout_fails_the_job_before_create`,
  `setup_planner::drive_check_ignores_a_stale_same_hour_entry_while_in_progress`,
  `server::setup::tests::immediate_outcome_rejects_in_progress_and_stale_entries`)*
- **FR-SETUP-07** — Only one setup apply job MUST run at a time (`409` for a
  second request), job history MUST keep the running job plus the newest 20
  finished jobs and prune again when a job reaches a terminal state, and an
  unknown job id MUST be `404`. *(tests:
  `server::setup::tests::job_manager_refuses_a_second_running_job`,
  `server::setup::tests::job_steps_report_progress_and_failure`,
  `server::setup::tests::completing_a_job_with_twenty_finished_entries_keeps_twenty`,
  `setup_planner::setup_job_unknown_id_is_404`)*

### 3.2 Identity & SSO (`FR-IDN`)

- **FR-IDN-01** — Users and groups MUST be stored in OpenLDAP under
  `dc=naslos,dc=local` (people: `ou=people`; groups: `ou=groups`).
- **FR-IDN-02** — Users MUST be creatable with uid, display name, email, and
  password. The uid MUST be normalized to lowercase and rejected if invalid.
- **FR-IDN-03** — Every user MUST have a stable integer `uidNumber`,
  derived deterministically when not supplied.
- **FR-IDN-04** — Group membership MUST be displayed in the Users table by
  **short name** (`jdoe`, `testgroup`), never as a full DN.
- **FR-IDN-05** — A user's `enabled` state MUST map from `shadowExpire`:
  absent or `-1` ⇒ enabled; `0` (or any past date) ⇒ disabled. Enable/disable
  MUST be togglable from the UI.
- **FR-IDN-06** — Groups MUST be creatable with an **optional** description;
  an empty description MUST be omitted from the LDAP entry, not stored as an
  empty value (LDAP rejects empty attribute syntax).
- **FR-IDN-07** — `groupOfNames` requires ≥1 member; internal placeholder
  members (e.g. `cn=placeholder`) MUST be filtered out of API responses.
- **FR-IDN-08** — All list endpoints (`/api/users`, `/api/groups`) MUST
  return a JSON **array** (`[]` when empty), never `null`. This is a hard
  contract: the UI MUST NOT freeze on empty directories.
- **FR-IDN-09** — Password changes MUST update both LDAP `userPassword` and
  the Samba NT hash (same password everywhere).
- **FR-IDN-10** — Web login MUST flow through Authelia forwardAuth; API
  routes behind Traefik MUST reject unauthenticated requests. The UI sign-out
  MUST check the logout response: a failure MUST surface an error with the
  portal as the fallback and MUST NOT redirect as if the session ended.
- **FR-IDN-11** — LDAP connectivity MUST NOT be established at process start.
  The client MUST connect lazily and re-establish the connection automatically
  after failure, so that:
  - LDAP being unavailable when the API starts (e.g. both pods restarting
    together) MUST NOT disable identity permanently;
  - an LDAP restart at runtime MUST be recovered from without restarting the
    API pod;
  - while LDAP is down, identity routes MUST return `503` whose body names the
    underlying cause, and MUST recover once LDAP returns.
- **FR-IDN-12** — LDAP outages MUST NOT make non-identity features unavailable:
  the dashboard, pools, disks, apps, shares and metrics MUST keep working, and
  the API pod MUST NOT be considered unready because of LDAP.
- **FR-IDN-13** — SMB authentication MUST work for directory users with no
  account created on the node. Since Samba attaches a session to a POSIX uid,
  the API MUST mirror each user's POSIX identity (`uidNumber`, `gidNumber`) and
  each group's membership into the NSS files the serving container resolves
  (`passwd`/`group`/`shadow` via `extrausers`), and MUST mirror the NT hash into
  Samba's passdb. The serving container MUST NOT need LDAP credentials, TLS
  material or network access to the directory.
- **FR-IDN-14** — A password change MUST apply to **new** SMB sessions, and the
  UI MUST state (a) that it is not instant and (b) that already-connected
  sessions keep the old credentials until the client reconnects. The convergence
  window MUST be bounded and tunable (`shares.confCheckInterval`).
- **FR-IDN-15** — Account state MUST track LDAP: disabling a user MUST deny SMB
  logins (`NT_STATUS_ACCOUNT_DISABLED`) while retaining the stored hash, so
  re-enabling needs no new password; deleting a user MUST remove both the
  passdb account and its NSS entry.
- **FR-IDN-16** — Change detection for the node's mirror MUST NOT rely on
  whole-second timestamps: two writes in the same second MUST both take effect.
- **FR-IDN-17** — Authelia MUST bind with a dedicated read-only account
  (`cn=authelia-service,ou=services,…`: `auth` on `userPassword`, `read`
  elsewhere, no `write` ACL), separate from the API/bootstrap write account
  (`cn=naslos-service`), so an Authelia compromise cannot modify groups or
  passwords. Existing directories need the new ACL applied out of band
  (fresh installs get it from the image); the account is created/updated by
  the bootstrap Job. *(drill: `openldap/image/test-authelia-acl.sh`)*
- **FR-IDN-18** — An open UI session MUST NOT render an Authelia challenge as a
  page error. When a same-origin `/api/*` request is challenged by forwardAuth
  (an HTML `401`, a `Location` to `/authelia`, or a followed redirect that ends
  on the portal), the UI MUST navigate to `/authelia/?rd=<current page>`. The
  redirect MUST be suppressed while already on the portal and for a short
  cooldown so it cannot loop, and genuine API `401`/`403` responses MUST remain
  errors. *(tests: `ui/tests/session.spec.ts`)*
- **FR-IDN-19** — `PUT /api/account/password` MUST change only the caller's
  password and MUST be reachable by the authenticated baseline
  (`naslos_users`), not admin-only. The body is
  `{currentPassword, newPassword}` and MUST NOT accept a uid. The current
  password MUST be verified by an LDAP bind as that user before the write, and
  a successful change MUST update both LDAP and the Samba NT hash through the
  same path as the admin password change (`FR-IDN-09`). Only the LDAP
  `invalidCredentials` (49) bind result means a wrong password; any other
  non-success result (for example `busy`, `unavailable`,
  `confidentialityRequired`, `unwillingToPerform`) or a transport failure MUST
  answer `503` without counting as a failed attempt. The route is an unsafe
  `PUT`, so the existing audit middleware records every attempt and its
  outcome. **[IMPLEMENTED]** *(tests:
  `user_routes_are_baseline_and_owner_routes_are_admin`,
  `account_password_is_baseline_and_needs_identity`,
  `password_verification_rejects_input_before_any_dial`,
  `only_invalid_credentials_is_a_wrong_password`,
  `the_body_cannot_name_a_target_uid`,
  `three_failures_ban_and_a_success_clears`)*
- **FR-IDN-20** — Password-change brute force MUST be regulated per uid in the
  style of Authelia: 3 failed current-password checks inside 2 minutes ban
  further attempts for 5 minutes, answering `429` with `Retry-After`; a
  success clears the counter. The ban check and the attempt it guards MUST be
  serialised per uid, so a parallel burst cannot exceed the retry budget.
  Every failed attempt remains in the audit log
  (FR-AUD-03). **[IMPLEMENTED]** *(tests:
  `three_failures_ban_and_a_success_clears`,
  `failures_outside_the_window_do_not_accumulate`,
  `a_parallel_burst_cannot_exceed_max_retries_binds`)*
- **FR-IDN-21** — The `/account` UI page MUST show the caller's account, the
  password-change form and a link to Authelia's TOTP/WebAuthn registration
  portal. The link MUST NOT be admin-gated. **[IMPLEMENTED]** *(test:
  `ui/tests/account.spec.ts`)*
- **FR-IDN-22** — The Authelia notifier MUST be derived from the API-owned
  SMTP alert-channel settings (the same relay configured under Notifications),
  so 2FA enrolment/elevated-session mail is delivered by email. The chart MUST
  seed a filesystem notifier that remains the fallback whenever SMTP is not
  configured or unusable. The API MUST render the notifier into its own
  Secret and restart Authelia only when the fragment changes; concurrent
  reconciles MUST be serialised so a save that races a delete leaves the
  latest state, never a removed relay; the wiring MUST
  be declarative and MUST survive a web upgrade without new installer
  override keys (`upgrade::overrides::KEYS` stays 8). Authelia MUST see exactly
  one notifier provider; the SMTP variant keeps `disable_startup_check` on so
  a relay outage cannot crash-loop authentication. Authelia's built-in password
  reset stays disabled: `FR-IDN-17` forbids the Authelia bind from writing
  passwords, so self-service changes use the verified `/account` path above.
  **[IMPLEMENTED]** *(tests: `no_smtp_keeps_the_filesystem_fallback`,
  `an_enabled_but_incomplete_channel_falls_back_safely`,
  `starttls_maps_to_the_submission_scheme`,
  `implicit_tls_and_plaintext_use_the_right_scheme_and_switches`,
  `the_fragment_always_has_one_provider`,
  `a_superseded_fragment_is_never_written`,
  `a_later_change_wins_even_while_a_write_is_in_flight`)*
- **FR-IDN-23** — An administrator lockout (lost password and/or lost second
  factor) MUST be recoverable from the installer recovery ZIP or an admin
  `talosconfig` without reinstalling the node. The exact steps MUST be
  documented in `docs/operations.md` and linked from the README.
  **[IMPLEMENTED — documented runbook]**

### 3.2.1 External directory (`FR-EXT`)

An operator MAY configure an external LDAP directory as an additional identity
source. Phase 1 is configuration-only: the internal OpenLDAP store remains the
default and the system of record, and **FR-IDN-01…16 continue to apply
unchanged**. Live source selection, AD domain join, Kerberos and the UI are
later phases; their requirements below are re-scoped in place to SHOULD/MAY
(post-1.0) with a written rationale under VER-5(b).

- **FR-EXT-01** — External-directory integration MUST be disabled by default,
  MUST NOT change request-time authentication, and MUST NOT alter the internal
  OpenLDAP, Samba-mirror or Authelia paths while disabled. *(tests:
  `directory::tests::disabled_by_default_and_requires_no_settings`)*
- **FR-EXT-02** — When enabled, the API MUST validate the external provider
  configuration at startup and MUST fail closed: every required field is
  present, DNs contain `=` and no control characters, attribute names are
  valid, search bases are inside the configured base DN, and the bind-password
  file is readable and non-empty. An invalid configuration MUST disable only
  the external source; the API, the internal directory and non-identity
  features MUST keep working. *(tests:
  `directory::tests::enabled_config_is_parsed_with_defaults`,
  `directory::tests::enabled_requires_the_core_fields`,
  `directory::tests::invalid_boolean_is_refused`,
  `directory::tests::dns_paths_and_attributes_are_validated`,
  `directory::tests::search_bases_must_stay_inside_the_base_dn`,
  `directory::tests::bind_password_file_is_required_absolute_and_non_empty`)*
- **FR-EXT-03** — Bind credentials MUST be read only from a mounted Secret
  file; inline/environment password values and chart values MUST NOT be
  accepted. The validated configuration MUST NOT retain the password, and no
  error or debug rendering may include it. *(tests:
  `directory::tests::the_secret_is_read_on_demand_and_never_stored_or_logged`,
  `directory::tests::bind_password_file_is_required_absolute_and_non_empty`)*
- **FR-EXT-04** — The external-directory configuration MUST require LDAPS with
  a configured CA bundle and MUST refuse a non-loopback plaintext host.
  *(tests: `directory::tests::tls_requires_an_absolute_ca_path`,
  `directory::tests::plaintext_ldap_is_refused_off_loopback`)*
- **FR-EXT-05** — User and group search bases and the uid, uidNumber, gidNumber
  and group-member attributes MUST be explicit configuration with deterministic
  defaults (`uid`, `uidNumber`, `gidNumber`, `member`; search bases default to
  the base DN). *(tests:
  `directory::tests::enabled_config_is_parsed_with_defaults`,
  `directory::tests::search_bases_must_stay_inside_the_base_dn`,
  `directory::tests::dns_paths_and_attributes_are_validated`)*
- **FR-EXT-06** — Phase 1 MUST accept only the `ldap` provider; an Active
  Directory provider value MUST be rejected until phase 2 implements it.
  *(tests: `directory::tests::active_directory_is_reserved_for_phase_two`)*
- **FR-EXT-07** — *(Post-1.0, SHOULD; re-scoped from MUST under VER-5(b):
  external directory live reads are a phase-2 feature and phase 1 is
  configuration-only, so this is not part of 1.0.)* Live external identity
  reads SHOULD be read-only and lazy, with the same outage semantics as
  FR-IDN-11/12, and SHOULD NOT write password or account changes back to the
  external directory.
- **FR-EXT-08** — *(Post-1.0, SHOULD; re-scoped from MUST under VER-5(b):
  phase-2 feature, not part of 1.0.)* External identities SHOULD be merged
  with internal identities deterministically: name/uid/gid collisions SHOULD
  be rejected or resolved by a documented, stable rule, and an external user
  SHOULD NOT silently shadow an internal user.
- **FR-EXT-09** — *(Post-1.0, SHOULD; re-scoped from MUST under VER-5(b):
  phase-2 feature, not part of 1.0.)* External users and groups SHOULD feed
  the Samba account mirror (FR-IDN-13) and share access (FR-SHR-07) only after
  their POSIX uid/gid mapping is stable and collision-checked.
- **FR-EXT-10** — *(Post-1.0, SHOULD; re-scoped from MUST under VER-5(b):
  phase-2 feature, not part of 1.0.)* Authelia SHOULD authenticate external
  identities only after the read-only merge and group mapping are implemented;
  enabling an external source SHOULD NOT lock out internal administrators.
- **FR-EXT-11** — *(Post-1.0, MAY; re-scoped from MUST under VER-5(b):
  AD domain join is phase 2, not part of 1.0.)* Active Directory domain join
  (Samba winbind/idmap) and the UI for configuring either provider are phase 2
  and MAY be added post-1.0.
- **FR-EXT-12** — *(Post-1.0, SHOULD/MAY; re-scoped from MUST under VER-5(b):
  Kerberos is phase 3, not part of 1.0.)* Kerberos realms/keytabs and NFS
  `sec=krb5` are phase 3 and SHOULD NOT be offered until NFS-Ganesha supports
  Kerberos. The NFS export path SHOULD remain `AUTH_SYS` (`SecType = sys`,
  `Active_krb5 = false`) and the UI SHOULD NOT advertise Kerberos before then.

### 3.3 Shares (`FR-SHR`)

- **FR-SHR-01** — Shares MUST be backed by ZFS datasets: a share path MUST be a
  folder on a mounted ZFS dataset — either the dataset's mountpoint or a
  subfolder of it — and the API MUST refuse a path that is not (the base
  directory's children are not necessarily datasets — Talos keeps `/var` on
  EPHEMERAL, so a plain directory there would hold data outside every pool,
  without checksums, snapshots or redundancy, and lose it on upgrade). A share
  path MUST exist as a folder; the API MUST provide folder creation and listing
  confined to the datasets so an operator can point a share at a new folder
  inside the pool without leaving the UI, and that creation MUST be refused
  outside the datasets and MUST NOT be able to delete non-empty folders. Folder
  creation MUST resolve the nearest existing ancestor inside canonicalised
  `/var/mnt`, create with `O_NOFOLLOW`/`mkdirat` (or an equivalent race-safe
  check), and give the new folder the share service ownership and mode
  (`10001:10000`, `02770`) or inherit the parent's ownership when it cannot
  chown. Share
  paths MUST be editable, and a path change MUST be validated like a create.
  `GET /api/shares/paths` MUST offer only dataset mountpoints, and the serving
  containers MUST log whether each share path is on a mounted filesystem.
  Mount points exposed to containers MUST use `mountPropagation: HostToContainer`
  so a dataset mounted after a pod starts is visible rather than the pod serving
  the underlying directory.
- **FR-SHR-02** — SMB (including Time Machine via the `fruit` VFS) MUST be
  served. AFP MUST NOT be offered — it is not served, and the API MUST reject
  it rather than accept a share nothing exports. NFS MUST also be served, in
  userspace: the Talos kernel has no NFS server (`nfsd`), so NFS is served by
  NFS-Ganesha (NFSv4 over TCP on the node's :2049) from an API-rendered config,
  and the NFSv4 path MUST NOT require `rpcbind`, a node account, or a kernel
  module. NFSv3 is not served (FR-NFS3). Every NFS share MUST be presented with
  a reachable address in the UI.
- **FR-SHR-03** — Effective Samba/NFS configuration MUST be retrievable from
  the API (`/api/shares/config/samba`, `/api/shares/config/nfs`).
- **FR-SHR-04** — Share definitions MUST be durable: they MUST survive an API
  pod restart and a chart upgrade. (An in-memory-only manager was the original
  defect.)
- **FR-SHR-05** — Share paths MUST be canonicalised before validation, and a
  path that escapes the ZFS base after canonicalisation (e.g.
  `/var/mnt/../etc`) MUST be rejected. A plain prefix check is not sufficient.
- **FR-SHR-06** — Rendered configuration MUST reach the node without the API
  needing cluster RBAC: the privileged agent MUST be the only writer of the
  host configuration, writing atomically, and MUST NOT rewrite unchanged files.
  A new configuration MUST NOT be applied unless it validates: the agent MUST
  reject structural SMB/Ganesha defects and run `testparm` when available, and
  the serving containers MUST still run `testparm` before reload. A failed
  apply MUST leave (or restore) the previous working configuration serving.
  Share names MUST reject `\`, `#`, `{` and `}`, and paths/descriptions MUST
  reject line-continuation characters (`\`) and comment starts (`#` in a
  description), so one field cannot inject a directive.
  *(agent validation + render tests)*
- **FR-SHR-07** — Share access MUST be restrictable by **user and by LDAP
  group**. Group entries MUST be rendered as `@group`, and the group's real
  membership MUST be resolvable on the node (see FR-IDN-13). A name MUST NOT be
  ambiguous between a user and a group.
- **FR-SHR-08** — The server MUST advertise itself so it is discoverable by
  browsing clients: mDNS (`_smb._tcp`) for Linux/macOS and WSD for Windows. The
  advertisement MUST be restricted to the LAN interface — advertising
  pod-network addresses MUST NOT happen — and MUST be best-effort: a discovery
  failure MUST NOT stop SMB from serving.
- **FR-SHR-09** — The UI MUST display, for each share, the address a client
  should use (`smb://<host>/<name>`), and MUST NOT display an address for a
  protocol that is not served.
- **FR-SHR-10** — The Samba `netbios name` MUST equal the advertised discovery
  name, so browsing clients and direct connections see one identity.
- **FR-SHR-11** — Any change that affects access MUST re-push the node's
  mirror: share create/update/delete, but also group membership changes, group
  delete, user create and user delete. A change that only mutates LDAP and
  never re-pushes would leave access stale.
- **FR-SHR-12** — Share list fields (`allowedHosts`, `validUsers`,
  `validGroups`) MUST be served as arrays, never `null`, including for
  definitions read back from disk (FR-IDN-08's rule applies to shares too).
- **FR-SHR-13** — SMB multichannel MUST be an explicit rendered server setting:
  `smb.conf` MUST contain `server multi channel support = yes|no` derived from
  configuration, and the default MUST preserve the serving image's Samba
  default (enabled on Linux from 4.15). Disabling it MUST NOT affect
  authentication, encryption, share access or any other SMB behaviour.
  *(render tests)*
- **FR-SHR-14** — Shadow copies MUST be a per-share, SMB-only opt-in (default
  off). When enabled, the renderer MUST stack the `shadow_copy2` module (from
  `vfs_shadow_copy2`) in front of
  the inherited `fruit`/`streams_xattr` modules and point it at the share's
  ZFS `.zfs/snapshot` directory (`shadow:snapdir`,
  `shadow:snapdirseverywhere`, `shadow:sort`,
  `shadow:format = naslos-%Y-%m-%d_%H-%M-%S`,
  `shadow:localtime = no`), exposing only snapshots whose names match the
  documented UTC timestamp format shared with FR-STO-10. A request that enables
  it on an `nfs`/`afp` share MUST be refused with a 400, and a share path with a
  `.zfs` component MUST be refused. The share form MUST expose the toggle
  (default off) for SMB shares and MUST NOT send it for NFS.
  *(render + validation + contract + UI tests)*
- **FR-SHR-15** — Audit logging MUST be a per-share, SMB-only opt-in (default
  off). When enabled, the renderer MUST stack `full_audit` last in the VFS list
  with a fixed prefix and an explicit success/failure operation list, and MUST
  route the records to Samba's file log (`full_audit:syslog = no`, plus
  `logging = file` and `log level = 1` while any audited share exists) because
  the serving container has no syslog daemon. It MUST NOT change
  authentication, access or share contents, and a request that enables it on
  an `nfs`/`afp` share MUST be refused with a 400. The share form MUST expose
  the toggle (default off) for SMB shares and MUST NOT send it for NFS.
  *(render + validation + contract + UI tests)*
- **FR-SHR-16** — A share path MUST NOT contain a `.zfs` component: the ZFS
  snapshot directory MUST NOT be exportable as a share. *(validation test)*
- **FR-SHR-17** — A share or SMB account store that is missing, zero-byte, or
  an empty JSON array MUST load as a valid empty store, so a fresh install can
  create its first share/account and the file is written on that first save.
  An existing unparsable store MUST NOT be overwritten: the API MUST preserve a
  `.corrupt-<timestamp>` copy, MUST fail closed with `503` on every mutation and
  apply, and MUST NOT change in-memory state until the candidate has been
  written to disk. *(store regression tests)*
- **FR-SHR-18** — Share applies MUST be ordered: each render carries a
  monotonically increasing revision with a nonce, applies are serialised in the
  API, and the agent MUST refuse a revision that is not newer than the applied
  one (surfaced as `409 Conflict`). *(revision tests)*
- **FR-SHR-19** — The rendered SMB server MUST disable MSDFS (`host msdfs =
  no`) so connections addressed by the mDNS/FQDN name are served as normal
  shares instead of being rejected by DFS path parsing, MUST enable
  `access based share enum = yes` so shares restricted by `validUsers` /
  `validGroups` are hidden from the browse list for users who cannot access
  them, and MUST listen on IPv4 only (`interfaces = 0.0.0.0/0`,
  `bind interfaces only = yes`) so an IPv6 `AAAA` resolution fails at TCP and
  the client falls back to IPv4 instead of looping on an authentication prompt.
  *(render + options tests)*

#### NFSv3 (`FR-NFS3`) — all `[OPEN]`

NFSv3 is not served in this release. The spike in [nfsv3.md](nfsv3.md) records
the evidence and the go conditions; the following requirements apply if the
feature is ever enabled.

- **FR-NFS3-01** — **[OPEN]** NFSv3 MUST remain disabled and unadvertised by
  default; with v3 off, the v4 export table and its client allow-lists MUST be
  unchanged.
- **FR-NFS3-02** — **[OPEN]** If enabled, NFSv3 MUST be an explicit opt-in
  profile and MUST keep `mount_path_pseudo = true`, so `<host>:/<share>` is the
  mount path for both v3 and v4 and no share has to be renamed.
- **FR-NFS3-03** — **[OPEN]** If enabled, the serving container MUST carry the
  portmapper (`rpcbind`) and NSM (Ganesha `Internal_statd` or `rpc.statd`)
  itself; it MUST NOT require a Talos host daemon, and every RPC port
  (111, 2049, MOUNT 20048, NLM 32803, NSM 662) MUST be fixed and declared.
- **FR-NFS3-04** — **[OPEN]** NFSv3 MUST be AUTH_SYS-only, LAN-scoped and
  root-squashed by default; enabling it MUST NOT widen the v4 client
  allow-list, change the v4 auth posture, or expose v3 beyond the configured
  NFS client CIDR.
- **FR-NFS3-05** — **[OPEN]** NLM/NSM state MUST survive a serving-container
  restart, or the lock-recovery limitation MUST be documented explicitly; mount,
  read/write and lock recovery MUST be verified with a live v3 client before
  the feature ships.

### 3.3.1 Access control (`FR-ACL`)

Dataset and share permissions are being introduced in slices; the decision
record is [`docs/acl.md`](acl.md). FR-STO-01's pool default (`acltype=posix`,
reported by OpenZFS; `posixacl` is an input alias) remains pinned: a move to
NFSv4 ACLs is a separate, explicit decision, never a silent default change.

- **FR-ACL-01** — ACL permission changes MUST be expressed as a fixed,
  allow-listed preset that maps to POSIX owner/group/other permissions and the
  corresponding base `u::`/`g::`/`o::`/`m::` entries. The system MUST NOT accept
  free-form ACL text, arbitrary ACL entries, raw `setfacl` arguments or a
  preset name that is not on the allow-list. An allow-listed preset MUST NOT
  grant write access to the other class. *(acl tests:
  `shares::acl::tests::preset_allow_list_maps_to_posix_mode_and_entries`,
  `shares::acl::tests::preset_names_round_trip_and_unknown_names_are_refused`,
  `shares::acl::tests::no_preset_grants_world_write`)*
- **FR-ACL-02** — Applying a preset MUST be refused when it would leave the
  Naslos service account without its required access to the dataset or share
  path: read and traverse for a read-only requirement, read/write/traverse for
  a read-write requirement. The check MUST evaluate POSIX owner, group
  (including supplementary groups) and other classes, and every allow-listed
  preset MUST keep the dataset owner's full access. *(acl tests:
  `shares::acl::tests::effective_permissions_follow_owner_group_other`,
  `shares::acl::tests::preset_that_locks_out_the_service_account_is_refused`,
  `shares::acl::tests::read_only_requirement_accepts_read_presets`,
  `shares::acl::tests::every_preset_keeps_owner_full_access`)*
- **FR-ACL-03** — The UI MUST provide a permission editor for a dataset or share
  folder that shows the owner, group, current mode/base ACL and selected preset,
  and lets an operator choose only an allow-listed preset. The editor reads the
  live ACL and writes a preset through the API, which validates it and asks the
  privileged agent to run `getfacl`/`setfacl`; the agent confines every path
  under `/var/mnt` (rejecting symlinks and `..`), passes argv only, and uses
  numeric uid/gid because the host has no LDAP NSS. Both parsers tolerate
  `getfacl`'s advisory `#effective:` suffix, and the agent's read also passes
  `-E` so it is not emitted, so a masked file stays readable. A write is refused unless
  the dataset is `acltype=posix` with `xattr=sa`: the agent parses both `zfs
  get` values through typed enums, so `posix` and its `posixacl` input alias
  are equivalent (`off`/`noacl`/`nfsv4`, a non-`sa` `xattr`, and an
  unrecognised value are all refused with a message naming the property).
  Every write records a hash-chained audit entry, and the UI also shows extra
  (named) groups and the live ACL's inferred preset (`custom` when none
  matches). *(acl tests:
  `shares::acl::tests::parses_getfacl_numeric_output_with_defaults_and_named_groups`,
  `shares::acl::tests::infer_preset_matches_the_owner_group_other_classes`,
  `agent::shares::acl::tests::access_argv_is_argv_only_and_numeric`,
  `agent::shares::acl::tests::confined_path_stays_under_datasets_base`,
  `agent::shares::acl::tests::acl_property_parser_accepts_the_real_openzfs_2_4_output`,
  `agent::shares::acl::tests::posixacl_is_an_accepted_alias_for_posix`,
  `agent::shares::acl::tests::off_and_nfsv4_are_refused_with_a_clear_message`,
  `agent::shares::tests::read_acl_accepts_the_reported_posix_acltype`,
  `agent::shares::tests::read_acl_tolerates_the_effective_comment_and_requests_no_effective`,
  `agent::shares::tests::parse_getfacl_tolerates_effective_comments_on_default_entries`,
  `agent::shares::tests::setfacl_argv_is_unchanged_by_the_effective_fix`,
  `shares::acl::tests::getfacl_parser_tolerates_the_effective_comment`,
  `shares::acl::tests::getfacl_parser_stays_strict_after_stripping_the_comment`,
  `server::share_acl::tests::path_must_be_inside_the_share_root`)*
- **FR-ACL-04** — Directory inheritance MUST be explicit: default ACL entries
  MUST be visible and editable, a new child MUST inherit them, and a recursive
  apply MUST require explicit confirmation of its scope. The editor can add the
  matching default entries (`inherit`), a directory-only concept the API refuses
  on a regular file, and a recursive apply is only accepted when `confirm_path`
  equals the target path (the explicit scope confirmation). The agent writes
  access and default sets with `setfacl --set`, so a stale named entry cannot
  survive. *(acl tests:
  `shares::acl::tests::for_preset_with_extra_groups_recomputes_a_wider_mask`,
  `shares::acl::tests::for_preset_without_inherit_has_no_default_entries`,
  `agent::shares::acl::tests::default_argv_uses_the_default_flag`,
  `server::share_acl::tests::path_must_be_inside_the_share_root`)*
- **FR-ACL-05** — An effective-access preview MUST state which layer it
  evaluates (dataset ACL, share access list, protocol identity) and MUST NOT
  claim a live probe when it is a calculation. The preview is a calculation over
  the live ACL and the share's `validUsers`/`validGroups`; it lists each layer's
  verdict and names the layer that decides the outcome (`share` is consulted
  before `acl`). It deliberately does not evaluate SMB `create mask`/`acl_xattr`
  or NFS `AUTH_SYS` identity differences, so it is labelled as a calculation.
  *(acl tests:
  `shares::acl::tests::effective_access_honours_the_mask_and_named_groups`,
  `shares::acl::tests::effective_access_is_capped_by_the_mask`,
  `shares::acl::tests::effective_access_named_user_entry_wins_over_groups`,
  `server::share_acl::tests::share_allow_list_admits_a_named_group`,
  `server::share_acl::tests::share_allow_list_denies_an_outsider`)*
- **FR-ACL-06** — The system MUST provide a Samba ACL mapping that does not
  silently create two access models: if Windows ACLs are stored opaquely, the
  UI MUST say that SMB and NFS see different permissions, or the backend MUST
  keep the dataset ACL authoritative for both protocols. **[OPEN]**
- **FR-ACL-07** — NFSv4 datasets (`acltype=nfsv4`) MAY be offered as an
  explicit per-dataset option only after Samba's ACL backend, NFS-Ganesha's
  NFSv4 ACL support, `aclmode`/`aclinherit` behavior and Windows identity
  mapping are proven; the pool default MUST remain FR-STO-01's `posix`
  (`posixacl` alias). **[OPEN]**
- **FR-ACL-08** — A dataset ACL-type migration MUST be explicit and have a
  planned rollback: the system MUST NOT flip `acltype` in place without a
  confirmation that states the conversion limits, MUST expose the ACL type per
  dataset so a mixed tree is visible, and MUST describe how a rollback restores
  the previous ACLs. Implemented: `GET /api/shares/acl/type` reports the
  dataset's `zfs get acltype` and the descendants a recursive change would touch;
  `POST /api/shares/acl/type` refuses unless the target is `posix`/`off`
  (`nfsv4` stays out under FR-ACL-07), an unchanged type is refused (never a silent no-op), and the
  caller confirms with the exact dataset name. It snapshots the dataset first
  (`naslos-acltype-pre-<nanos>`, `-r` for a recursive change) and returns
  operator rollback instructions that state `acltype` is not translated and that
  the rollback discards later writes. A dataset that any share record owns, an
  app mounts, or a VM disk tree owns is refused (`409`); a recursive change also
  refuses when a VM-named descendant (which the base subtree scan cannot see) is
  a VM disk tree, so the consumer is quiesced first.
  Because `acltype` is inheritable, a non-recursive change leaves inheriting
  descendants following the new value (though only the changed dataset is
  snapshotted). In `zfs rollback`, `-r` deletes snapshots newer than the target
  on the named dataset and does **not** recurse, so a recursive migration's
  rollback names the base **and every snapshotted descendant** individually (no
  empty snapshot name is ever emitted; with none, the response says there is no
  automatic rollback). The target is normalized (`POSIX`/`posixacl` → `posix`)
  before it reaches the agent. The pool default stays the `posix` of FR-STO-01;
  `zfs` is argv-only.
  *(tests: `agent shares::acl::tests::acltype_migration_only_offers_posix_and_off`,
  `...rollback_instructions_use_zfs_flag_semantics`,
  `...rollback_instructions_name_every_snapshotted_descendant`,
  `...rollback_instructions_never_emit_an_empty_snapshot`,
  `rust/agent/tests/shares.rs::read_dataset_acltype_reports_the_type_and_descendants`,
  `...migrate_dataset_acltype_snapshots_then_sets_the_property`,
  `...migrate_dataset_acltype_recursive_uses_the_recursive_scope`,
  `...migrate_dataset_acltype_refuses_nfsv4_and_a_no_op`,
  `rust/api/tests/share_acl.rs::acl_type_is_exposed_per_dataset`,
  `...acl_type_migration_requires_the_dataset_confirmation`,
  `...acl_type_migration_refuses_nfsv4`,
  `...acl_type_migration_refuses_a_path_outside_the_share_root`,
  `...acl_type_migration_refuses_a_dataset_a_share_is_serving`,
  `...a_recursive_migration_refuses_a_vm_tree_descendant`,
  `...acl_type_migration_forwards_the_normalized_target`,
  `rust/agent/tests/shares.rs::migrate_dataset_acltype_aborts_when_the_snapshot_set_is_unknown`,
  `rust/agent/tests/shares.rs::migrate_dataset_acltype_keeps_the_snapshot_on_a_set_failure`,
  `...acl_type_migration_sends_the_snapshot_and_records_an_audit_entry`)*
- **FR-ACL-09** — Live ACL writes MUST be validated in the API and applied by
  the privileged agent, never by the unprivileged API or by a browser-supplied
  command. A write MUST record an audit entry, offer a dry-run, and have a
  documented recovery path for a service-account lockout. Implemented: every
  applied write records a `shares.acl.set` audit entry and an explicit ACL-type
  migration records `shares.acltype.migrate`; a `dry_run: true` PUT validates
  fully and returns the mode/entries a write WOULD produce without applying and
  without a write-audit entry; the service-account lockout recovery is
  documented in [acl.md](acl.md#8-recovering-from-a-service-account-lockout).
  The dry-run runs the same ACL-support and default-on-file pre-checks as the
  write, so it refuses those identically (a recursive write also needs
  `confirm_path`, which a dry-run skips because it changes nothing) and keeps the
  live setuid/setgid/sticky bits in the preview.
  *(tests: `rust/api/tests/share_acl.rs::a_dry_run_previews_the_mode_and_entries_without_a_write`,
  `...a_dry_run_refuses_what_the_write_would_refuse`,
  `...a_dry_run_keeps_the_live_setuid_setgid_and_sticky_bits`,
  `...acl_type_migration_sends_the_snapshot_and_records_an_audit_entry`)*

### 3.4 App catalog & install (`FR-APP`)

Apps come from **git-based chart repositories** (an official repository plus
admin-added ones) rather than a compiled-in list; each app is a chart directory
with a sibling `naslos-app.yaml` install-config. See
[app-catalog.md](app-catalog.md).

- **FR-APP-01** — Apps MUST be defined as entries discovered from configured
  chart repositories, each with display metadata, a Helm chart and a
  JSON-Schema config form. *(catalog_test.go)*
- **FR-APP-02** — App configuration forms MUST be generated from the app's
  JSON Schema.
- **FR-APP-03** — Installing/upgrading an app MUST be a Helm operation **from the
  cloned local chart path** in the `naslos-apps` namespace. **[OPEN]** — the
  Rust port drives the bundled `git` and `helm` CLIs (verified checksums in
  `rust/api/Dockerfile`), so the “MUST NOT require a binary” clause is not met;
  the spec needs either an amendment or an embedded library.
- **FR-APP-04** — Start/stop MUST scale replicas 0↔N and MUST preserve PVCs.
  **[OPEN]** — no route exists yet; uninstall/install is the supported path.
- **FR-APP-05** — A source MUST declare public, HTTPS-token or SSH-deploy-key
  authentication; credentials MUST come from Kubernetes Secrets and MUST NOT be
  returned by the API. *(chartsrepo tests)*
- **FR-APP-06** — Repository ingestion MUST resist path traversal and symlink
  escapes, and MUST refuse pathological repositories (size/file-count guard).
  *(chartsrepo tests)*
- **FR-APP-07** — Sources MUST map channels to git branches; an unknown channel
  MUST be rejected rather than silently falling back. Each app exposes the
  channels it is available in, and a **user source overrides the official source
  on name collision**. *(catalog tests)*
- **FR-APP-08** — `naslos-app.yaml` MUST validate: the name MUST equal the folder
  name and be a DNS-1123 label, service ports MUST be in range, and service-name
  templating MUST be limited to the release name. *(catalog tests)*
- **FR-APP-09** — Catalog refresh MUST use a cached clone with a TTL and MUST
  fall back to the stale clone when the remote is unreachable. *(chartsrepo
  tests)*
- **FR-APP-10** — Exposure MUST be orthogonal toggles: `baseDomain`, `subdomain`,
  `tls`, `auth`, `localOnly`, `internet`, `peers`, plus the D9 `level` (FR-NB-13);
  `localOnly` stays derived/backward compatible (`true` for Local, `false` for
  Private/Public) and older records without `level` migrate on load. The
  `baseDomain` MUST be selectable
  among the configured domains (primary first, default the primary) and an
  unconfigured one MUST be rejected. Turning `tls` off MUST NOT inherit
  subdomain HSTS; an empty `subdomain` MUST remove the route (cluster-internal
  only); `auth` MUST be offered only when the selected base domain is in the
  effective SSO list. `internet` MUST default to on. Turning it off MUST be
  accepted only for an app in a dedicated (isolated) baseline namespace, where
  the app MUST be denied public egress while keeping cluster DNS and
  same-namespace traffic; the API MUST reject the opt-out for privileged or
  shared namespaces, whose policy always allows public egress (excluding
  cluster, LAN, link-local, and NetBird CGNAT `100.64.0.0/10` ranges).
  Cross-app traffic across per-app namespaces MUST be denied by default and
  opened only for explicitly declared `peers` via API-managed `<app>-peers`
  (egress) and `<app>-peer-ingress` (ingress) NetworkPolicies. The exposure editor
  MUST flag an exposed route without auth or TLS and MUST require an explicit
  acknowledgement before saving it; changing to a non-SSO domain MUST warn
  that Authelia login was turned off rather than doing so silently.
  *(routing tests, apps tests, server tests)*
- **FR-APP-11** — The API MUST own one Traefik `IngressRoute` per app plus its
  middlewares in the platform apps namespace (where the domain wildcard TLS
  `Secret` lives), targeting the app's `Service` in its own namespace, and the
  per-app Internet-egress `NetworkPolicy` in the app namespace; it MUST
  reconcile them on startup and delete them on uninstall. An app namespace
  MUST NOT receive a copy of the wildcard TLS private key (R-002). When an app
  installs into a dedicated (isolated) baseline namespace with `internet` on,
  the API MUST apply the egress policy **before** the Helm install wait, remove
  it if the install fails, and sweep API-created policies left by an
  interrupted install before the reserved namespace is reused (and at
  startup). *(routing tests, apps tests; startup call in `main.rs` after
  SEC-2026-H9)*
- **FR-APP-16** — When a manifest declares no route target, the API MUST
  discover the release's Services from its Helm labels, route to one, and expose
  the candidates for the operator to pick. *(discovery_test.go)*
- **FR-APP-17** — An app whose manifest sets `privileged: true` (a VPN sidecar
  needing `NET_ADMIN`, which PSA `baseline` forbids) MUST install into the
  separate privileged apps namespace, with its own Role and routing; all other
  apps MUST stay under `baseline`. Such an install MUST additionally carry
  `privilegedConfirmed: true`, and the UI MUST show a separate privileged
  warning; a missing confirmation is a 400. *(chart render + routing/apps tests,
  `privileged_installs_need_a_second_confirmation`)*
- **FR-APP-20** — With per-app isolation enabled, an installed app MUST run in
  its own namespace (a fixed pool is prepared by the chart) with PSA, quota and
  a default-deny NetworkPolicy. The chart MUST provision more slots than are
  usable by default, and the owner MAY raise or lower the usable limit from the
  UI up to the provisioned count without a platform upgrade (persisted across
  restarts and upgrades, never below the installed app count); exceeding the
  provisioned count requires a platform upgrade. An app MAY select any number of
  registered
  datasets at install and on reconfigure, and each MUST be exposed through a
  PV/PVC whose `hostPath` is that dataset only (privileged apps receive the host
  path directly). The API MUST inject the authoritative `datasets` list — one
  `{name, mountPath: "/datasets/<name>", claim|hostPath}` entry per dataset —
  strip client-supplied `datasets`/`datasetsClaim`/`datasetsClaims` values, and
  never hand a chart the `/var/mnt` root. The production overlay and fresh
  installs MUST disable the legacy shared `naslos-datasets` PV/PVC entirely, so
  VM datasets, the Buddy store and other siblings under `/var/mnt` are not
  app-visible; the legacy claim exists only for installs that opt into it.
  Records that carry datasets MUST be migrated once to that layout, and a
  record without a per-app namespace MUST NOT gain or change datasets without a
  reinstall. *(chart render gate + `apps::dataset_layout_tests` +
  `apps::value_schema_tests` pool-limit tests)*
- **FR-APP-21** — An app install MAY select a ZFS pool for the chart's own
  persistence PVCs. When `pool` is set the API MUST reject a pool that does not
  exist, provision a pool-scoped local-path provisioner and StorageClass
  (`naslos-pool-<slug>-<hash>`, path `/var/mnt/<pool>/apps`), and set every
  chart `persistence.*.storageClass` to that class. The default (no pool)
  remains `local-path`. *(apps tests, live drill)*
- **FR-APP-22** — The Installed apps view MUST show catalog identity, the
  installed and latest chart versions, an update signal and live per-app usage.
  `GET /api/apps` MUST add `displayName`, `icon`, `iconUrl`,
  `installedVersion` (live Helm version when readable, else the record),
  `latestVersion`, `latestSource`, `latestChannel`, `updateAvailable`,
  `imageUpdateAvailable`, `imageCurrent` and `imageLatest` (the last two are
  short running/served digests when an image update is offered);
  `GET /api/apps/updates` MUST return the
  `{count, apps:[{name, installedVersion, latestVersion, imageUpdate}]}`
  summary without Helm calls (an image-only update uses the cached drift
  snapshot from FR-APP-27, never a registry call); `GET /api/apps/usage` MUST
  aggregate the kubelet `stats/summary` (CPU `usageNanoCores`, memory
  `workingSetBytes`, cumulative `network.rxBytes`/`txBytes`) per app, answer
  **200** even when unavailable (`available:false` + `error`), and report
  unknown numeric values as `null`. Chart update availability MUST be false
  for an empty latest version, an orphaned record or a missing catalog entry,
  and MUST NOT report a downgrade as an update. The upgrade action MUST be
  `PUT /api/apps/{name}` with `{}`. Reading `nodes`/`nodes/proxy` MUST be a
  separate read-only ClusterRole (`get`/`list` on nodes, `get` on
  nodes/proxy) with no write or exec. *(apps update tests, app_usage tests,
  chart render gate)*
- **FR-APP-23** — The catalog MUST be refreshed in the background at
  `CHARTS_TTL` (default 15m) and the snapshot rebuilt each cycle; a failed
  refresh MUST keep the previous snapshot and fall back to the stale clone. The
  one-time dataset-layout migration MUST stay chained to the first refresh.
  *(chartsrepo tests, `main.rs` refresher)*
- **FR-APP-24** — The app detail drawer MUST show the app's live logs: a
  read-only log stream for a pod/container of the app, with pod and container
  pickers, a follow toggle and a bounded buffer. `GET /api/apps/{name}/pods`
  MUST list only pods in that record's namespace (filtered by
  `app.kubernetes.io/instance` when the namespace is shared) with their phase,
  start time and containers; streaming MUST reuse the owner-gated
  `/api/ws/logs` socket. The API's `pods/log` access MUST be `get`-only and, for
  isolated apps, granted by the per-namespace isolation ClusterRole.
  *(chart render gate + audit assertion, live drill)*
- **FR-APP-25** — The app detail drawer MUST let the owner edit the app's
  container CPU/memory requests and limits for the chart's `resources` values,
  in both the flat (`resources.requests|limits`) and per-component
  (`resources.<component>.requests|limits`) layouts the catalog charts use.
  Saving MUST enqueue the normal upgrade job (`PUT /api/apps/{name}` with
  `{values:{resources}}`), preserving resource keys the form does not edit.
  The submitted `resources` object (including its `requests`/`limits` and
  per-component maps) MUST replace the stored object rather than deep-merge,
  so a key omitted by the form is cleared; an empty object clears all limits,
  and explicit `null` entries are pruned as removals. *(apps
  `resource_quantity_tests`)* The
  API MUST reject an invalid CPU/memory quantity (anything other than a
  non-negative decimal with an optional decimal or binary suffix) on install and
  upgrade before Helm runs, and MUST reject aggregate totals above the app
  namespace's `naslos-app-quota`. `GET /api/apps/{name}/quota` MUST report that
  quota (`{available, namespace, hard}`) so the drawer shows the effective cap.
  The quota itself MUST be configurable (`apps.isolation.quota`). Clearing a
  field MUST remove it from the complete `resources` object the drawer sends
  (never as JSON `null`), and a reload after the upgrade MUST show the
  request/limit gone.
  *(apps::resource_quantity_tests, UI check)*
- **FR-APP-26** — A chart MAY declare `capabilities: [env]`. For such a chart
  the owner MUST be able to set custom environment variables per installed app.
  Values MUST live only in a platform-owned Secret `naslos-env-<release>` in the
  app's namespace (labels `app.kubernetes.io/managed-by: naslos`,
  `naslos.io/app: <name>`), MUST NOT be written to the app record or Helm
  values, and MUST NOT be returned by `GET /api/apps`; `GET /api/apps/{name}`
  MUST return the names, with `null` values for `secret` variables. The API
  MUST validate names (`^[A-Za-z_][A-Za-z0-9_.-]*$`, ≤128 bytes, unique, no
  `NASLOS_` prefix) and size (≤100 variables, ≤32 KiB per value, <512 KiB in
  total), and MUST reject a non-empty list when the chart lacks the capability
  (400). It MUST write the Secret before Helm, delete it when the install fails
  or the app is uninstalled, and change the `naslosEnvChecksum` Helm value on
  every value change so the pod template annotation rolls the workload. Names
  the chart itself sets on the containers that mount the Secret MUST be rejected
  after rendering it (`env var X is set by the chart`). An upgrade MUST treat an
  omitted `env` as unchanged and a `secret` variable with `value: null` as
  keep-stored; it MUST snapshot and restore the Secret across a failed Helm
  operation, and a chart that drops the capability MUST keep the Secret and
  record a warning instead of failing. *(app_env tests, catalog tests, apps
  record tests, Playwright)*
- **FR-APP-27** — The Installed view MUST offer an update when the registry
  serves a different digest for an installed app's image tag (a floating tag
  such as `latest`), not only when the catalog chart version changes. The API
  MUST compare a live pod's `imageID` digest with the tag's top-level
  registry digest *or* its `linux/amd64` manifest digest (runtimes report
  either); only pods whose phase is `Running` and that are not terminating
  count, so a completed or failed pod from an earlier ReplicaSet MUST NOT keep
  an already-applied update offered. Cache lookups for `IMAGE_CHECK_TTL`
  (default 1h), normalize
  `docker.io`/`index.docker.io` to `registry-1.docker.io`, and never report an
  update for a digest-pinned image, an unreadable registry, or a catalog chart
  older than the installed one. The background catalog cycle and the manual
  Refresh MUST rebuild the per-app drift snapshot; list and update-summary
  requests MUST NOT make registry calls, and the manual Refresh MUST NOT block
  its HTTP response on the registry scan. Every successful upgrade with a known
  drift MUST force a re-pull of only the drifted containers
  (`imagePullPolicy: Always` plus a `naslos.io/image-refresh` pod annotation),
  wait for the bounded rollout, and record a failed pull/rollout in the app's
  `lastError` while keeping the drift for retry. The chart MUST allow API-only
  egress to HTTPS registries (`networkPolicy.imageEgress`, default on).
  *(images tests, apps update tests, chart render gate, live drill)*
- **FR-APP-28** — App values marked secret by the catalog schema (`format:
  password` or `writeOnly: true`) MUST be redacted at every nesting depth by
  walking the schema's JSON-pointer paths, not by comparing leaf names with
  top-level keys. The pointer list MUST be persisted on the record
  (`secretPaths`) and returned to the UI as `redactedKeys` so a later read can
  still redact when the catalog entry is unavailable; a client echoing a redacted nested value back as `null` on an
  upgrade MUST keep the stored value. When the catalog has no entry and the
  record has no persisted pointer list, every value MUST be omitted from the
  response (`valuesOmitted: true`) rather than returned unredacted. *(apps
  record/redaction tests)*
- **FR-APP-29** — An install MUST record the source, channel and exact chart
  version it resolved, and an upgrade MUST resolve the chart from that recorded
  source/channel; a different source is only used when the request pins it
  explicitly, so a user source that later wins the bare app name cannot silently
  take over an installed app. A request MAY pin `source`, `channel` and
  `chartVersion`; a pinned version MUST match the version in the copied chart.
  Every install/upgrade MUST render from a private copy of the chart taken under
  a per-source read lock, so a concurrent refresh cannot change the tree while
  Helm reads it, and cache freshness MUST be tracked per exact channel rather
  than per source. *(catalog pinning tests, chartsrepo snapshot tests)*
- **FR-APP-30** — An install MUST roll back every resource the attempt created
  when it fails after provisioning: dataset claims/PVs, their registry
  attachments, the env Secret and any pre-created egress policy. A namespace
  handed back by a failed attempt MUST be swept by platform label before reuse
  (claims/PVs and env Secrets of apps with no record), and a release with the
  same name left by a timed-out attempt MUST be removed first. A Helm write
  MUST have an outer guard longer than its wait plus rollback, and a timed-out
  write MUST schedule a detached uninstall/rollback. Startup MUST backfill
  releases that have no record as orphaned records so they stay visible and
  uninstallable. *(apps lifecycle tests, helm tests)*
- **FR-APP-31** — Exposure updates MUST serialize with the app's lifecycle lock
  and be refused with `409` while an install/upgrade/uninstall job for the app
  is running, and MUST write only the exposure-owned fields. The app store MUST
  behave transactionally: a failed durable save MUST restore the in-memory
  record (upsert/update/delete). A registry image lookup MUST reject a
  non-public registry host (IP literal, loopback/private, single-label or
  `.local`/`.internal`/`.svc`) and resolve names through a public-only resolver
  so DNS cannot rebind the request. The seeded official source name MUST be
  reserved (an admin source cannot overwrite it), source URLs MUST NOT embed
  credentials, and a source's `lastError` MUST have URL credentials redacted.
  `split_chart` MUST parse a trailing semver including prerelease/build
  suffixes. *(apps store tests, images tests, chartsrepo tests, helm tests)*
- **FR-APP-19** — Chart installs MUST run as a namespaced identity that cannot
  create Traefik `IngressRoute`/`Middleware` or cert-manager objects; the API
  MUST own the app's route and certificate. *(chart render gate:
  `naslos-helm-apps` Role excludes `traefik.io`/`cert-manager.io`)*
- **FR-APP-18** — Install, upgrade and uninstall MUST run as **background jobs**
  with an observable stage (`preparing` → `installing` → `finalizing`).
  `POST /api/apps`, `PUT /api/apps/{name}` and `DELETE /api/apps/{name}` MUST
  validate, enqueue and answer `202 {jobId, state:"running"}` instead of blocking
  on Helm; the job MUST run under a server-owned context so a disconnected
  client cannot cancel it, its state MUST be observable via
  `GET /api/apps/jobs/{id}` (and `GET /api/apps/jobs`), and a second job for an
  app that already has one running MUST be rejected with `409`. *(server
  app_jobs tests, apps tests)*
- **FR-APP-12** — Installing a third-party chart MUST require an explicit
  confirmation in the request (`confirmed: true`), plus
  `privilegedConfirmed: true` when the catalog entry is privileged (FR-APP-17).
  *(server tests)*
- **FR-APP-13** — Base domains and their cert-manager ACME DNS-01 certificates
  MUST be manageable, with the provider and its solver driven by the declarative
  registry (§3.9): built-in `cloudflare`, `rfc2136` and raw `passthrough` behavior
  MUST be preserved and OVH MUST be supported, with staging/production
  environments; the wildcard Certificate MUST cover the domain and
  `*.<domain>`. *(certs tests)*
- **FR-APP-14** — A release found in the cluster without a catalog match MUST be
  surfaced as **orphaned** rather than silently uninstallable. *(apps tests)*
- **FR-APP-15** — Authelia MUST protect every base domain in the effective SSO
  list — the primary domain plus domains promoted at runtime from the Domains
  page, seeded by the chart-declared `sso.domains` — including app subdomains.
  A promotion MUST take effect live: the API MUST render the SSO fragments,
  restart Authelia, and serve the portal on the promoted domain (Authelia's
  session cookie is per domain, so without a portal there the login redirect
  404s); the primary MUST NOT be demotable, and a domain MUST NOT be demoted
  while an installed app requires auth on it. *(chart render: authelia-config +
  naslos-authelia-sso; authelia tests; routing tests; server tests)*
- **FR-APP-28** — The exposure UI MUST require an explicit confirmation before
  saving `auth: false`, and MUST warn when a base-domain change would flip
  authentication off. The exact strings are normative (UI-02):
  - Confirmation title: `Turn off authentication for this app?`
  - Confirmation body: `Without Authelia, anyone who can reach this app's address can use it. Only turn authentication off if the app has its own login or is meant to be public.`
  - Confirm action: `Turn off authentication`
  - Cancel action: `Keep authentication on`
  - Domain-change warning: `Changing the base domain to {baseDomain} turns authentication off because {baseDomain} is not in the SSO domain list. The app will be reachable without an Authelia sign-in.`
  - Domain-change confirm: `Change domain and turn authentication off`
  - Domain-change cancel: `Keep the current domain`
  *(UI-02; server tests, UI review)*
- **FR-APP-29** — The reduced Helm identity MUST NOT hold `Ingress` or
  `NetworkPolicy` write rights in any app namespace, the native Kubernetes
  Ingress provider and default `IngressClass` MUST be disabled, and a
  fail-closed admission policy MUST reject `Ingress`/`NetworkPolicy` writes
  from that identity and any object whose `metadata.namespace` differs from the
  request namespace. *(scripts/test-app-isolation.sh; chart render)*
- **FR-APP-30** — App TLS MUST terminate on a `Secret` that already lives in the
  platform apps namespace; the API MUST NOT write a `kubernetes.io/tls`
  `Secret` or copy a private key into an app namespace. *(routing tests:
  `exposure_never_renders_a_tls_secret_or_key`,
  `app_route_lives_in_the_platform_namespace`)*
- **FR-APP-31** — The parent-domain Authelia session cookie MUST stay available
  to `forwardAuth` for SSO, but it MUST be deleted from the request before an
  app backend receives it. *(routing tests:
  `cookie_strip_runs_after_forwardauth_on_every_app_route`;
  scripts/test-app-isolation.sh)*


### 3.5 Dashboard & metrics (`FR-MET`)

- **FR-MET-01** — A background collector MUST poll the Talos API, publish a
  `SystemMetrics` snapshot to the metrics manager, and collect once
  immediately at startup.
- **FR-MET-02** — Collection interval MUST default to **5 seconds** and be
  overridable via `METRICS_INTERVAL_SECONDS`.
- **FR-MET-03** — `GET /api/metrics` MUST return the live snapshot with this
  shape (all byte quantities in **bytes**, not KB):

  ```json
  {
    "cpu":     { "usagePercent": 1.7, "cores": 6, "loadAvg1": 0.1, "loadAvg5": 0.2,
                 "loadAvg15": 0.1, "model": "AMD Ryzen 5 3600 6-Core Processor",
                 "temperatureC": 45.0,
                 "perCore": [ { "core": 0, "usagePercent": 1.2, "frequencyMhz": 3600 } ] },
    "memory":  { "total": 10441696256, "used": 3108004864, "free": 3217534976,
                 "available": 7153684480, "usagePercent": 29.7, "swapTotal": 0, "swapUsed": 0,
                 "arcSize": 2147483648, "arcMax": 6442450944 },
    "disk":    { "total": 43580284928, "used": 5165384704, "free": 38414900224, "usagePercent": 11.8 },
    "network": { "bytesSent": 462901472, "bytesRecv": 1348276586,
                 "packetsSent": 755373, "packetsRecv": 797224,
                 "interfaces": [ { "name": "eth0", "ipAddress": "" } ] },
    "zfs":     { "pools": [ { "name": "tank", "size": 0, "alloc": 0, "free": 0,
                              "usagePercent": 0.0, "health": "ONLINE" } ] },
    "system":  { "hostname": "talos-…", "uptime": 18654, "os": "Talos Linux",
                 "kernel": "6.18.51-talos", "talosVersion": "v1.14.1" },
    "updatedAt": "2026-09-12T01:30:00Z"
  }
  ```
- **FR-MET-04** — Disk metrics MUST reflect the writable root filesystem. On
  Talos, `/` is a read-only squashfs; the collector MUST prefer the `/var`
  mount (EPHEMERAL partition) and fall back to `/` only if `/var` has zero
  size.
- **FR-MET-05** — Memory MUST be converted from Talos `MemInfo` (KB units,
  mirroring `/proc/meminfo`) to bytes. The collector MUST also publish the ZFS
  ARC size (`arcSize`) and upper bound (`arcMax`) from
  `/proc/spl/kstat/zfs/arcstats` when the host exposes them, and MUST leave both
  at zero (without failing the rest of the snapshot) on a host without ZFS ARC
  stats. The dashboard MUST show the ARC figure separately from application
  memory so reclaimable cache is not mistaken for anonymous pressure.
- **FR-MET-06** — Network totals MUST be summed from `/proc/net/dev` using
  the real byte/packet columns; the header line MUST NOT be parsed as an
  interface.
- **FR-MET-07** — `GET /api/dashboard` MUST return the dashboard view model
  and MUST overlay **live** ZFS pool data from the agent (agent is the source
  of truth for pool state) even between collection ticks.
- **FR-MET-08** — The dashboard UI MUST auto-refresh every **5 seconds**
  without a page reload, skip overlapping in-flight requests, and stop its
  timer on navigation (`onDestroy`).
- **FR-MET-09** — The UI MUST display a visible error message when the
  dashboard API is unreachable, and MUST NOT render the Go zero-time
  (`0001-01-01…`) as a timestamp.
- **FR-MET-10** — The dashboard MUST show each network interface with its address:
  the routable IPv4 where there is one (otherwise the routable IPv6), never the
  loopback or a link-local address, and the interface name alone when no address
  can be determined. Interface names and counters come from `/proc/net/dev`;
  addresses come from the node's Talos `AddressStatus` resources, and a failure to
  read them MUST NOT hide the rest of the metrics. Multi-node metric aggregation
  remains **[OPEN]** (this is a single-node product).
- **FR-MET-11** — CPU detail MUST include the model name, logical core count,
  1/5/15-minute load averages, and per-core usage derived from two
  `/proc/stat` samples (a bounded delta, not the since-boot average). Per-core
  frequency MUST be included when `/proc/cpuinfo` exposes it. The collector
  MUST also publish the CPU temperature from a CPU-like `hwmon`
  (`coretemp`/`k10temp`/`zenpower`/`cpu`) or, failing that, a thermal zone; an
  absent sensor MUST be `temperatureC: null` and MUST NOT fail the metrics.
- **FR-MET-12** — The dashboard MUST show the CPU model, load averages,
  temperature (or an explicit "not exposed on this node" message), and one
  usage bar per logical core. The per-core count MUST match `cpu.cores`.

### 3.6 Logs & terminal (`FR-LOG`)

- **FR-LOG-01** — Log streaming and shell access MUST use WebSockets
  (`/api/ws/logs`, `/api/ws/exec`).
- **FR-LOG-02** — The web terminal MUST run a shell in a privileged container
  with the host mounted (Talos has no shell by design), deployed by the chart
  and switchable off with `terminal.enabled`. The container MUST NOT need ZFS
  packages of its own: it reaches the host's tooling through `chroot /host`, so
  it runs the binaries matching the kernel module.
- **FR-LOG-03** — The terminal MUST NOT require typing a pod name: the API MUST
  list namespaces and pods (with their containers) and mark the shell container,
  and the UI MUST preselect it.
- **FR-LOG-04** — The exec endpoint MUST accept only shell names from a fixed
  set (never an arbitrary command), MUST resolve the container rather than guess
  (an ambiguous pod is an error naming the containers), MUST reject a pod that is
  not running, and MUST validate namespace/pod names against DNS-1123 so a caller
  cannot shape an API path.
- **FR-LOG-05** — The interactive session MUST carry window resizes, so
  full-screen tools are usable: the browser MUST send the terminal size on open
  and on every resize, and the server MUST apply it as the session's TTY size.
- **FR-LOG-06** — A failed session MUST be diagnosable: the endpoint MUST answer
  a plain GET (no upgrade) with the resolved target or the reason it cannot
  attach, because a browser cannot read the status of a failed WebSocket
  handshake.
- **FR-LOG-07** — The API's terminal permissions MUST be least-privilege: pods,
  pods/log and pods/exec scoped to the Naslos namespace by a Role, and only
  namespace listing granted cluster-wide.
- **FR-LOG-08** — The terminal MUST be served only to requests that prove an
  authenticated session, and MUST fail closed without it: the API MUST require
  the proxy-issued shared secret (SEC-10) *and* the identity header its
  authenticating proxy injects (Authelia's `Remote-User` via Traefik
  `forwardAuth`, which replaces any client-supplied value). The chart MUST route
  those paths from the proxy straight to the API, and MUST NOT expose an
  unauthenticated listener that could reach them.

### 3.7 Notifications (`FR-NTF`)

- **FR-NTF-01** — System events (Talos / Kubernetes / ZFS) MUST push to ntfy
  topics with a severity level. The settings UI MUST treat the server URL,
  topic, email and token as write-only: never prefill them, show configured
  placeholders from the `has*` flags, send only values the operator edited,
  and send an empty string only for an explicit clear. A plaintext-HTTP
  acknowledgement MUST be an explicit checkbox with a warning.
- **FR-NTF-02** — The API MUST expose `POST /api/notifications/test` to send
  a test notification.
- **FR-NTF-03** — ntfy settings responses MUST NOT echo the server URL, topic,
  email address or token: `GET /api/notifications` MUST return only
  `category: "ntfy"`, presence flags (`hasServerUrl`, `hasTopic`,
  `hasAuthToken`, `hasUrlToken`, `hasEmail`), `allowInsecureHttp`, the routed
  events and minimum severity. Those destination values are write-only: an
  omitted field keeps the stored value and an empty string clears it. An
  enabled channel MUST have a non-empty server URL and topic (400 otherwise),
  a redirect MUST NOT count as success, and delivery errors MUST be
  category-only (never the publish URL or topic). A bearer token over
  plaintext `http` MUST be refused unless `allowInsecureHttp` is explicitly
  set, and that acknowledgement MUST be written to the audit log.

### 3.7.1 Alert channels (`FR-ALT`)

These requirements generalize alerting beyond the single ntfy sink. They are
additive: ntfy keeps its existing behavior (FR-NTF-01/02) and settings.

- **FR-ALT-01** — Every alert channel MUST have its own enabled switch, routed
  event set and minimum severity, and one event MUST be deliverable to any
  subset of channels. Delivery to each channel MUST be independent: a failure
  or timeout in one MUST NOT suppress or delay the others. *(webhook tests:
  `routing_honours_events_and_severity`,
  `a_failing_channel_does_not_suppress_the_other`,
  `disabled_or_unrouted_events_are_dropped_without_network`)*
- **FR-ALT-02** — The generic webhook channel MUST accept only `http`/`https`
  targets, MUST refuse a URL with embedded credentials, and MUST refuse a
  target that resolves to a loopback, private, link-local, CGNAT, metadata,
  benchmark, reserved, ULA or IPv4-mapped non-public address. It MUST
  syntax-check the URL and a literal address when settings are saved and
  resolve the host asynchronously at send time with `tokio::net::lookup_host`,
  pin the connection to the vetted address, and follow no redirects. A
  bearer token over plaintext `http` MUST be refused unless
  `allowInsecureHttp` is explicitly set and audited. *(webhook tests:
  `url_validation_accepts_public_http_targets`,
  `url_validation_refuses_bad_schemes_and_credentials`,
  `url_validation_refuses_non_public_targets`; contract test
  `webhook_test_route_requires_enabled_and_guards_at_send_time`). A bearer
  token over plaintext `http` MUST require an explicit, audited
  `allowInsecureHttp` acknowledgement in the UI.
- **FR-ALT-03** — A webhook delivery MUST be a JSON `POST` whose stable shape
  is `source`, `event`, `title`, `message`, `severity` and `tags`, and it MUST
  NOT contain channel settings, credentials or the bearer token. *(webhook
  test: `payload_shape_is_stable_and_carries_no_settings`)*
- **FR-ALT-04** — Webhook delivery MUST be a single attempt with a finite
  timeout, no retry queue and no unbounded buffering. A response body MUST be
  read only up to a fixed bound and MUST NOT be surfaced in an error, a log or
  an API response. A 3xx response MUST be a failed delivery (redirects are
  disabled), so only a 2xx is success. Delivery errors MUST NOT contain the target URL, its path or
  query, or the token. *(webhook tests:
  `a_failing_channel_does_not_suppress_the_other`,
  `test_action_is_not_gated_by_event_routing`; contract test
  `webhook_channel_crud_never_returns_the_token`)*
- **FR-ALT-05** — The webhook URL and bearer token MUST be write-only: the
  settings response MUST expose only `category: "webhook"` plus
  `hasUrl`/`hasAuthToken`/`hasUrlToken`, an omitted field MUST keep the stored
  value, an empty string MUST clear it, and the settings file MUST be mode
  `0600`. The UI MUST show configured placeholders rather than the values,
  send only edited fields, and require an explicit clear to send an empty
  string. *(webhook test:
  `settings_survive_a_reload_and_the_token_stays_write_only`; contract test
  `webhook_channel_crud_never_returns_the_token`)*
- **FR-ALT-06** — The API MUST expose a webhook test action that sends a
  non-routed `test` payload, requires the channel to be enabled, and reports a
  disabled channel as a client error rather than a false success. *(webhook
  tests: `test_action_requires_an_enabled_channel`,
  `test_action_is_not_gated_by_event_routing`; contract test
  `webhook_test_route_requires_enabled_and_guards_at_send_time`)*
- **FR-ALT-07** — An SMTP/email channel MUST be configurable with host, port,
  TLS mode (`starttls`, `implicit` or `none`), sender, recipients and optional
  write-only credentials, routed by the same event/severity rules as
  FR-ALT-01. TLS MUST validate the server certificate; there is no insecure
  mode. Credentials MUST be persisted only in the mode-`0600` settings file
  (never returned by the API) and MUST require STARTTLS or implicit TLS. The
  target guard MUST allow an explicitly configured RFC1918 relay while still
  refusing loopback, link-local/metadata, CGNAT, ULA and embedded credentials.
  Delivery MUST be a single bounded attempt, and an error or log line MUST NOT
  expose the host, username, password or message. *(SMTP tests:
  `target_policy_allows_lan_relays_and_public_hosts_but_not_special_addresses`,
  `tls_modes_and_credentials_are_validated`,
  `settings_survive_a_reload_and_the_password_stays_write_only`,
  `message_shape_is_rfc5322_and_subject_is_sanitized`,
  `send_path_refuses_an_unknown_tls_mode_from_a_hand_edited_file`,
  `starttls_does_not_wait_for_a_second_greeting`,
  `a_multibyte_separator_is_rejected_without_panicking`,
  `a_multiline_reply_is_bounded_by_lines_and_bytes`; contract tests
  `smtp_channel_crud_never_returns_the_password`,
  `smtp_test_route_requires_enabled_and_guards_at_send_time`)*
- **FR-ALT-08** — **[OPEN]** SNMP traps MUST be a configurable channel
  (version, target, community/credentials from a Secret) routed by the same
  event/severity rules as FR-ALT-01. *(no test yet; backend not implemented)*
- **FR-ALT-09** — Syslog forwarding MUST be a configurable channel
  (`udp`/`tcp`/`tls`, target, facility) routed by the same event/severity rules
  as FR-ALT-01. The payload MUST be a bounded RFC 5424 message that carries only
  the event fields, never channel settings or credentials. TLS MUST validate
  the collector certificate. The target guard is the LAN-aware one from
  FR-ALT-07. *(syslog tests:
  `payload_is_rfc5424_with_pri_and_event_msgid`,
  `payload_sanitizes_control_characters_and_the_msgid`,
  `payload_is_bounded`, `target_policy_allows_lan_collectors_and_refuses_special_addresses`,
  `send_path_refuses_an_unknown_protocol_from_a_hand_edited_file`,
  `tcp_send_tries_every_vetted_address`;
  contract test `syslog_channel_crud_and_test_route`)*
- **FR-ALT-10** — Pool capacity MUST be alerted through every enabled channel
  when a pool's usage reaches a configurable warning, critical and emergency
  threshold (defaults 80 %, 90 %, 95 %). The thresholds MUST be editable through
  the API and UI, MUST be strictly ascending, and MUST be validated on save. The
  re-arm margin MUST be below both the lowest threshold and `quotaPercent` (and
  below 100), so a latched alert can always re-arm. A pool crossing one or more
  thresholds MUST alert once, at the highest level reached; it MUST re-arm only
  after usage drops below the latched threshold minus a configurable margin
  (default 5 %). The fired level MUST be persisted so a restart does not
  re-alert, and a pool that is deleted MUST be dropped from the persisted state.
  The API MUST return `400` for a `Policy::validate()` failure and `500` for a
  store/IO save failure (validation runs first), and a required threshold sent
  as an explicit `null` MUST be refused rather than silently keeping the old
  value. If the policy file cannot be written, the latch MUST still be kept in
  memory for the running process (and the failure logged) so an unwritable
  state volume does not re-alert every poll. *(tests: `capacity_crossing_alerts_once_and_rearms_with_margin`,
  `alert_policy::tests::capacity_alerts_once_at_the_highest_crossed_threshold`,
  `alert_policy::tests::capacity_hysteresis_rearms_only_below_the_margin`,
  `alert_policy::tests::thresholds_are_validated`,
  `alert_policy::tests::the_store_round_trips_policy_and_fired_state`,
  `alert_policy::tests::a_failed_save_still_updates_the_in_memory_latch`,
  `contract::alert_policy_round_trips_and_rejects_bad_thresholds`)*
- **FR-ALT-11** — A dataset whose `quota` (or `refquota` when no `quota` is set)
  is at or above a configurable near-full percentage (default 90 %) MUST alert
  through every enabled channel, once per crossing with the same hysteresis
  margin as FR-ALT-10, and the fired state MUST persist across a restart. A
  `quota` is compared against the snapshot-inclusive `used`; a `refquota` is
  compared against the dataset's own `referenced` bytes (excluding snapshots and
  children), so a snapshot-heavy dataset with a `refquota` is not misreported
  as full. A dataset without a quota MUST NOT alert, and a removed dataset MUST
  be dropped from the persisted state. The agent's dataset listing MUST expose
  the exact quota, refquota, used and referenced bytes so this is evaluated from
  real values, and the API's dataset type MUST decode the agent's camelCase
  wire names. *(tests: `quota_near_full_alerts_once`,
  `quota_uses_refquota_when_quota_is_absent`,
  `refquota_compares_referenced_bytes_not_snapshot_inclusive_used`,
  `alert_policy::tests::quota_near_full_alerts_once_and_rearms`,
  `agent::tests::a_real_agent_dataset_payload_decodes`,
  `zfs_dataset::all_datasets_preserves_the_quota_columns`)*
- **FR-ALT-12** — A finished scrub that reports one or more errors MUST raise a
  scrub-error alert through every enabled channel, once per distinct error
  report; a clean scrub MUST clear the latched detail, and a scrub still in
  progress, a cancelled or paused scrub, or a pool that never scrubbed MUST NOT
  alert. Only a completed `scrub repaired`/`scrub finished` outcome with a
  nonzero error count is error-bearing. The latched detail MUST persist across a
  restart. A scheduler-started scrub that finishes with data errors MUST raise
  `scrub_error` only, not also `job_failure`. *(tests:
  `scrub_errors_alert_once_per_detail`,
  `alert_policy::tests::scrub_errors_are_detected_from_the_scan_line`,
  `alert_policy::tests::cancelled_and_paused_scrubs_are_not_errors`,
  `zfs_agent::scrub_schedule_does_not_alert_job_failure_for_data_errors`)*
- **FR-ALT-13** — Every background job failure that has no more specific event
  MUST emit a `job_failure` alert through every enabled channel: local
  replication, scheduled snapshot and scheduled scrub (a scrub that could not
  start or hit a command error). A scheduled scrub that completes with data
  errors MUST NOT emit `job_failure` (the health watcher's `scrub_error` owns
  it, so one dirty scrub does not alert twice). Buddy and cloud backup runs
  already emit `backup_failure` and MUST keep it. A retryable
  agent-unreachable retry (owned by the health watcher's agent-unreachable
  alert) MUST NOT emit a per-tick job failure; only a terminal failure alerts.
  App install/upgrade/uninstall failures MUST emit `job_failure` when a
  notifier is wired. *(tests: replication job-failure path, storage-schedule
  `fail_storage_schedule`, app-job `notify_failure`)*

### 3.7.2 Historical reporting (`FR-RPT`)

The bounded store, recorder, API and dashboard section are implemented
([reporting.md](reporting.md)). The store is an embedded append-only file on a
dedicated reporting volume; it does not bundle, require or depend on
Prometheus, Grafana or an external time-series service.

- **FR-RPT-01** — A background recorder MUST persist a bounded local time
  series for CPU, memory, network, ZFS pool usage and disk health/SMART values.
  The store MUST be embedded on a persistent node-local state volume (its own
  reporting PVC); Naslos MUST NOT bundle, require or depend on Prometheus,
  Grafana, or an external time-series service. *Implemented
  (`rust/api/src/reporting.rs`): allowlisted CPU, memory, per-second network
  rates for physical interfaces, ZFS pool used/alloc/free and disk
  temperature/wear; tests `ingest_records_series_and_derives_closed_rollups`,
  `disk_smart_values_are_recorded_when_present`.*
- **FR-RPT-02** — Recording MUST retain at most three resolutions — raw/1-minute
  for 24 h, 5-minute rollups for 7 d and 1-hour rollups for 30 d — and MUST
  prune anything older than 30 d. The number of recorded series MUST be a fixed
  allowlist (no per-app, per-container or per-process cardinality), and a query
  MUST be capped in points. *Implemented: `retention_prunes_each_resolution_and_keeps_the_30_day_floor`,
  `series_registry_holds_stable_ids_and_caps_cardinality`,
  `query_downsampling_caps_points`, `buckets_floor_at_boundaries`.*
- **FR-RPT-03** — History writes MUST be best-effort and MUST NOT block or fail
  the live metrics collector. A missing, locked or corrupt history database MUST
  degrade to "no history" and MUST be recreatable without affecting live
  metrics, alerts, shares or the dashboard. *Implemented: the recorder is a
  separate task, writes are off the collector path, a corrupt header is moved
  aside, a corrupt/truncated tail is repaired, and an unopenable store answers
  `available:false`; tests `corrupt_tail_is_truncated_and_the_store_keeps_writing`,
  `corrupt_header_is_moved_aside_and_recreated`,
  `a_directory_instead_of_a_file_degrades_to_unavailable`. History scans are
  streamed record-by-record: queries and retention filter by resolution, series
  and window before allocating, and the startup scan is released before the
  rollup rebuild. A prune rewrite opens the replacement handle before the
  rename, so a failed reopen cannot leave appends on an unlinked inode; test
  `a_failed_rewrite_keeps_the_store_appendable`.*
- **FR-RPT-04** — The API and UI MUST expose only the 24 h, 7 d and 30 d views
  over the fixed series allowlist, authenticated like every other owner route,
  and MUST NOT return unbounded raw samples. *Implemented: `GET /api/reports`
  and `GET /api/reports/series` on the admin-only owner router, plus the
  dashboard History card; tests `server::reports::tests::*`,
  `ranges_are_an_enum_not_a_duration`.*

- **FR-RPT-05** — ZFS pool `fragmentation_percent` MUST come from the agent
  pool inventory (`zpool list -Hp -o name,fragmentation`) through the pool
  struct and `PoolMetrics`, and MUST be recorded as a per-pool
  `zfs.<pool>.fragmentation_percent` series (unit `percent`). It MUST NOT be
  synthesized: a pool whose fragmentation `zpool` cannot report (`-`) or a
  failed read leaves the field absent and records no series.
  *Implemented (`rust/agent/src/zfs/operations.rs` `pool_fragmentation`,
  `rust/api/src/reporting.rs`); tests
  `zfs::operations::tests::fragmentation_is_parsed_exactly_and_never_invented`,
  `zfs_agent::pools_expose_the_fragmentation_percent`,
  `reporting::tests::zfs_pool_fragmentation_is_recorded_from_the_agent_value`,
  `reporting::tests::a_pool_without_fragmentation_records_no_zero_series`.*

Remaining `[OPEN]` for reporting:

- **FR-RPT-06** — **[OPEN]** A live drill MUST compare one hour of recorded
  history with `/api/metrics` on the production node and confirm the store stays
  under its size cap across a restart. *(no test yet; requires the node)*
- **FR-RPT-07** — **[OPEN]** A dedicated Reporting page (beyond the dashboard
  section) and Playwright coverage for the range selector, seeded points and the
  empty/corrupt state. *(no test yet; the API contract and unit tests cover the
  current dashboard section)*

### 3.8 Buddy Backup (`FR-BUD`)

Buddy Backup lets one instance push encrypted backups to another instance, or to
a standalone container receiver, without the receiver being able to read them.
See `docs/buddy-backup.md`.

- **FR-BUD-01** — Every instance MUST be able to act as both a receiver and a
  sender; the receive API MUST live at `/api/buddy/v1/*` and the standalone
  `naslos-buddy-receiver` container MUST serve the identical routes, so a sender
  needs no special case per receiver flavour (SQLite-free, ZFS-free).
- **FR-BUD-02** — Backups MUST be encrypted **client-side** with AES-256-GCM
  before they leave the sender, using a fresh per-chain 256-bit data key that is
  wrapped with the owner's key encryption key (KEK) and stored in the signed
  manifest. The receiver MUST NOT hold, request or be able to derive the KEK: it
  stores ciphertext and wrapped keys only.
- **FR-BUD-03** — Requests MUST be authenticated with an Ed25519 keypair owned by
  the sender (OpenSSH form): the signature MUST cover the method, the full request
  URI, the SHA-256 of the body, a timestamp and a nonce. The receiver MUST reject
  a timestamp outside 5 minutes of its clock and MUST reject a repeated nonce.
  Enrollment of a first key MUST be possible with a single-use token. The signed
  audience MUST identify the receiver instance uniquely, derived from a
  per-instance random id (the display name is not unique and MUST NOT be the
  audience), and the sender MUST learn it from the authenticated `/status`
  discovery call.
- **FR-BUD-04** — The payload MUST be sent as independently sealed, fixed-size
  chunks whose nonce is derived from a per-chain prefix and the chunk index, and
  whose AEAD additional data MUST bind the source, the chain, the index and the
  plaintext length, so that reordering, swapping, truncation or cross-source
  substitution is detectable.
- **FR-BUD-05** — A push MUST be resumable: interrupting it MUST NOT require
  re-sending what the receiver already holds, and resuming MUST verify the stored
  chunks against the sender's own bytes and MUST fail rather than mix two versions
  of the data into one chain.
- **FR-BUD-06** — A chain MUST NOT be restorable until its manifest is published,
  and the receiver MUST refuse a manifest whose listed chunks are not all present,
  so "the latest backup" can never point at an incomplete chain. The manifest MUST
  be signed by the sender's key and MUST record a SHA-256 per plaintext chunk so
  the owner can verify integrity independently of the receiver.
- **FR-BUD-07** — The receiver MUST report, per key: free space, bytes stored,
  optional quota, the sources it holds, their current chains, and the time of the
  last backup; the sender MUST be able to display these.
- **FR-BUD-08** — A receiver MUST enforce per-key scope (allowed source prefixes,
  no path traversal, no absolute sources) and an optional per-key quota, and MUST
  refuse a chunk that would exceed it.
- **FR-BUD-09** — The owner MUST be able to prune a source to the newest N
  lineages and to revoke a key. Revoking MUST stop new pushes immediately and
  MUST NOT be presented as a deletion of existing backups. A lineage is a full
  chain plus its GUID-contiguous incrementals; `keep` counts lineages, the
  lineage holding the newest chain is always retained, and a lineage is
  deletable only when a newer lineage has a published full. A prune MUST delete
  whole lineages, newest link first and manifest before chunks, so it can never
  orphan an incremental whose base was kept, and an endless incremental lineage
  is retained whole (the sender's periodic forced full rebases it). A chain
  directory with no manifest is reclaimed only after 24 h untouched
  (`UNPUBLISHED_CHAIN_GRACE`), so a live upload is never deleted mid-flight,
  and a manifest that exists but cannot be read is treated as published and
  kept. *(tests:
  `buddy::store::tests::a_forced_full_never_deletes_the_oldest_full_first`,
  `buddy::store::tests::an_endless_incremental_lineage_is_kept_whole`,
  `buddy::store::tests::an_incremental_whose_base_is_gone_never_protects_a_lineage`,
  `buddy::store::tests::a_duplicate_full_starts_a_new_lineage`,
  `buddy::store::tests::a_prune_deletes_the_manifest_before_the_chunks`,
  `buddy::store::tests::an_unpublished_chain_is_reclaimed_without_touching_a_lineage`,
  `buddy::store::tests::an_unpublished_chain_inside_the_grace_window_survives`,
  `buddy::store::tests::a_chain_whose_manifest_is_unreadable_is_treated_as_published`)*
- **FR-BUD-10** — Unknown keys, unsigned requests, stale timestamps, replayed
  requests, out-of-scope sources, tampered chunks and tampered manifests MUST each
  fail with an explicit error; a restore MUST never write unverified data.
- **FR-BUD-11** — An instance MUST be able to back up its own datasets without an
  external tool: the API MUST drive the node's `zfs send` through the agent, stream
  it (never buffering a whole dataset in memory) into the encrypted push, and MUST
  send incrementally whenever the receiver already holds the base snapshot,
  identified by its ZFS GUID rather than by name. It MUST refuse to send a dataset
  that is not mounted in the node's own mount namespace, because such a send
  captures an empty filesystem while reporting success (the pod mount-propagation
  trap).
- **FR-BUD-12** — The agent MUST expose `zfs send`/`zfs receive` as streams, and MUST
  validate every dataset and snapshot name it is given before it reaches a command
  line (`SEC-1`). Streaming calls MUST NOT be bound by the control-plane client's
  180 s timeout.
- **FR-BUD-13** — An interrupted instance-side send MUST be resumable, and safely so:
  a manifest MUST NOT be published for a stream that did not arrive whole, the resume
  MUST repeat the same stream (same snapshot, same chain, same data key) so the
  receiver can skip what it already holds, and a chain whose recorded snapshot no
  longer exists MUST be abandoned rather than guessed at.
- **FR-BUD-14** — A restore MUST rebuild the sequence a backup needs - the last full
  send followed by each incremental in order - MUST refuse a sequence whose base
  chain is missing rather than applying half a backup, and MUST offer verification
  that decrypts and hashes the stored stream without touching ZFS.
- **FR-BUD-15** — Scheduled backups: an instance MUST be able to back its datasets
  up on an interval cadence (hourly / daily / weekly with a run-at time in UTC),
  persisted across restarts. A run missed while the API was down MUST fire once on
  startup (catch-up). A run MUST be able to target several buddies at once: each
  destination is an independent chain with its own resume state, a failure at one
  MUST NOT prevent or fail the others, and the entry MUST record the outcome per
  destination (overall `ok` only when every destination succeeded). A scheduled run
  MUST apply the entry's retention (`pruneKeep`) on success and MUST notify via
  ntfy on success (`backup_success`) and on failure (`backup_failure`), gated on the
  notification settings' enabled events. A schedule MUST force a full send every
  `fullEvery` runs (default 30, 0 disables) when retention is enabled
  (`pruneKeep` > 0), so an endless incremental lineage is periodically rebased
  onto a fresh full that the receiver can reclaim; the counter resets after each
  forced full and a schedule file without the field loads with the default. A
  scheduled forced full MUST still pass the normal publish evidence checks (an
  operator's explicit manual `force` is the only path that skips them). *(tests:
  `server::buddy_schedules::tests::an_old_schedule_file_loads_with_full_every_defaulting_to_30`,
  `server::buddy_schedules::tests::full_every_is_configurable_and_round_trips`,
  `server::buddy_schedules::tests::a_full_is_forced_on_the_nth_send_and_the_counter_resets`)*
- **FR-BUD-16** — Owner UI: the `/backups` page MUST show the instance identity,
  the schedules, live progress of a manual send, the receiver status and a
  verify view. A manual send MUST run as an async job (`202` + pollable
  progress + cancellation) and MUST refuse a second send for the same
  (receiver, source) or dataset while one runs. Cancelling MUST abort an
  in-flight transfer promptly rather than waiting for the current chunk request
  to return. A restore from the UI MUST require an explicit confirmation naming
  the destination dataset.
- **FR-BUD-17** — A schedule MUST only reference a dataset that exists on the node
  when it is created (an exact match, not a pool-prefix guess), so a typo fails at
  creation rather than at the first run.
- **FR-BUD-18** — Loading an identity MUST NOT discard a stored KEK. When
  `BUDDY_KEK` differs from the key persisted in `buddy-identity.json` the load
  MUST fail closed with a migration error that names both backups, because
  silently replacing the KEK makes every received chunk undecryptable. An
  upgrade MAY import the file KEK into the Secret (`buddy.kekImport`) exactly
  once; the operator MUST back up the identity file and the KEK Secret before
  that migration.
- **FR-BUD-19** — A restore MUST verify every chain of the sequence end-to-end
  before the first `zfs receive`, MUST snapshot an existing destination before
  applying, MUST record the applied-chain progress beside the identity, and MUST
  roll the destination back (or leave it untouched) if any chain fails. A
  partially applied restore MUST NOT be reported as successful.
- **FR-BUD-20** — A sender MUST retain the snapshot it just published and prune
  older Buddy snapshots according to the configured keep count (at least one), so
  repeated sends do not leak snapshots on the source dataset. It MUST never
  destroy a snapshot that is another receiver's incremental base. The protected
  set is this send's target plus every receiver with a persisted anchor for
  this dataset and source, each contributing its newest published `toGUID`; the
  anchors directory is enumerated, so an ad-hoc send's receiver is protected
  without a schedule entry, and an anchor expires 30 days after its last
  successful send so a retired receiver cannot pin a snapshot forever. The keep
  count applies only to the unprotected rest, and no network call to another
  receiver is made. *(tests:
  `server::buddy_send::tests::two_receivers_with_different_bases_both_survive`,
  `server::buddy_send::tests::keep_n_prunes_only_old_unprotected_snapshots`,
  `server::buddy_send::tests::a_snapshot_with_an_empty_guid_is_prunable`,
  `server::buddy_send::tests::an_anchor_is_per_receiver_source_and_dataset`,
  `server::buddy_send::tests::every_receivers_anchor_protects_its_guid_but_not_this_sends`,
  `server::buddy_send::tests::a_retired_receiver_stops_pinning_after_the_anchor_retention`)*
- **FR-BUD-21** — The signed manifest's `createdAt` MUST be canonicalized to
  millisecond precision before signing and verification, so a Rust and a Go
  implementation produce identical signed bytes for the same timestamp.
- **FR-BUD-22** — Buddy receive MUST be API-owned state, not a Helm toggle
  (D1). The chart MUST always render the receive plumbing (peer routes, KEK
  gating for the sender identity, enrollment token, fixed pools mount) and the
  API MUST decide at runtime whether receive is enabled and which dataset it
  uses. Until a receive dataset is configured the public `/api/buddy/v1/*`
  routes MUST answer `503` (the historical disabled shape), and enabling or
  disabling receive MUST NOT require a pod-spec change or a restart. A web
  upgrade MUST NOT reset receive: the setting lives in the versioned node
  settings file on the state volume, which the installer override rebuild never
  writes. *(tests: `node_settings::tests::an_installer_upgrade_does_not_reset_a_ui_enabled_receive`,
  `upgrade::overrides::tests::rebuild_never_carries_api_owned_node_settings`)*
- **FR-BUD-23** — The receive dataset MUST be chosen through the admin-only
  `GET|PUT /api/system/settings` node-settings endpoint and validated through
  the agent: it MUST exist, be mounted in the node's mount namespace, be
  unencrypted (the receiver stores ciphertext and must not need a ZFS key), and
  be a child dataset under the pools root. A dataset that overlaps a registered
  app dataset (including a shared one, or one attached to an app) or a share
  path MUST be refused with `409` naming the owner, before the agent chowns the
  dataset root. The candidate mountpoint MUST be reserved in the dataset
  registry (under the same lock its registration path uses) before the agent
  chowns it, so a concurrent `POST /api/datasets/registry` cannot register a
  dataset that overlaps a receive change in flight; the reservation is released
  on failure. The agent MUST hand the dataset root
  to the API user; the API MUST reach it only through a fixed read-write pools
  mount (a runtime hostPath cannot be added without a pod-spec change) and MUST
  enforce that the selected dataset's agent-reported mountpoint maps inside
  that mount, rejecting `..`, absolute and out-of-root paths. The pod's fixed
  pools mount is not narrowed by that check (it also carries the share group);
  the accepted residual is recorded in docs/buddy-backup.md. A dataset change
  MUST take effect for subsequent requests without moving a chunk already in
  flight. *(tests: `node_settings::tests::rooted_mapping_rejects_traversal`,
  `datasets::tests::the_buddy_store_cannot_use_a_registered_or_shared_dataset`,
  `datasets::tests::a_receive_reservation_blocks_a_concurrent_registration_until_commit`,
  `datasets::tests::a_receive_claim_refuses_an_already_registered_dataset`,
  `server::buddy::tests::a_receive_apply_reserves_the_mountpoint_before_the_agent_chowns_it`,
  `zfs::buddy::tests::an_unencrypted_dataset_is_accepted`,
  `zfs::buddy::tests::an_encrypted_dataset_is_refused`)*
- **FR-BUD-24** — A receiver MUST NOT serve peers from the saved setting
  alone: startup MUST answer `503` until the saved dataset has been revalidated
  through the agent, and the startup reconciler MUST re-read the setting on each
  retry and stop if an admin changed or disabled it. A seed carries only the
  legacy mountpoint; the dataset name MUST be resolved through the agent. When
  the reconciler cannot validate a dataset it MUST clear the live receiver only
  if the setting's generation is unchanged (checked under the apply lock), so it
  cannot wipe a receiver an admin just published.
  *(tests: `state::tests::startup_does_not_publish_a_saved_receiver_before_agent_validation`,
  `node_settings::tests::a_stale_generation_cannot_re_enable_after_a_disable`,
  `node_settings::tests::a_seed_keeps_the_mountpoint_for_agent_resolution`,
  `server::buddy::tests::a_reconciler_clear_does_not_wipe_a_newly_published_receiver`)*

### 3.9 Dynamic DNS & DNS providers (`FR-DNS`)

DNS providers are **declarative**: a provider is described by a YAML file
(metadata, credential fields, an optional cert-manager DNS-01 solver and an
optional DDNS driver). The registry is the embedded defaults plus an optional
mounted override directory, shared by domains/certificates and Dynamic DNS. The
API keeps A/AAAA records pointed at the appliance's current public IP. See
[dynamic-dns.md](dynamic-dns.md).

- **FR-DNS-01** — Providers MUST be declared in YAML (built-in defaults plus an
  optional override directory); a provider that uses a built-in cert-manager
  solver or a built-in DDNS driver MUST require no code change. An invalid or
  unreadable override MUST be skipped with a logged error and surfaced by
  `GET /api/providers`, never fatal. *(providers tests)*
- **FR-DNS-02** — DDNS entry CRUD MUST NOT return credential values or
  credential-bearing config: the API MUST return only the Secret name, which
  credential fields are set, the export-safe `providerConfig` keys (sensitive
  and free-form `updateUrl`/`body` values omitted, their names reported in
  `redactedProviderConfigKeys`). Secret fields and legacy credential keys
  submitted through the API MUST be written to a Kubernetes Secret and MUST
  NOT be persisted in plaintext in the entry store; a credential submitted
  explicitly empty MUST be removed from the Secret (clearing is revocation).
  The UI MUST not prefill redacted values, MUST show them as configured
  instead, and MUST send only edited fields (an empty string only from an
  explicit clear). *(ddns tests, `TestDdnsNeverReturnsCredentialValues`)*
- **FR-DNS-03** — A background reconciler MUST detect the public IP on an
  interval (`DDNS_INTERVAL_SECONDS`, default 300) from an ordered list of
  sources (HTTP URLs and DNS fetchers `dns:opendns`/`dns:google`), DNS-resolve
  each enabled record, and call the provider only when the public IP is not
  already among its resolved addresses; a resolution failure MUST update rather
  than silently skip. It MUST apply a per-record update cooldown
  (`DDNS_UPDATE_COOLDOWN_SECONDS`, default 300), and record
  `lastIP`/`lastStatus`/`lastError`/`lastRunAt`/`nextRunAt`/`lastUpdateAt`. A
  detection or update failure MUST be recorded, not fatal. *(ddns tests,
  audit.sh egress assertion)*
- **FR-DNS-04** — DDNS provider credentials MUST live in Kubernetes Secrets in
  the key-custody namespace (`datasetEncryption.keysNamespace`, default
  `naslos-keys`), never in the apps namespace or a pod environment: user apps
  and arbitrary Helm charts run in (or mount any Secret from) the apps
  namespace, while DDNS credentials are read only by the API. The namespace's
  Role grants Secret `get/create/update/patch/delete` and deliberately no
  `list`/`watch`. Naslos-generated Secrets MUST be named `naslos-ddns-<id>` and
  carry `app.kubernetes.io/managed-by=naslos-api` and
  `naslos.io/ddns-entry=<id>`; an operator-supplied `credentialsSecret` MUST
  still be a DNS-1123 name starting with `naslos-` and MUST already exist in
  the key-custody namespace. Deleting an entry MUST delete only a
  Naslos-created Secret (managed label or the generated name). On upgrade, a
  credential Secret that exists only in the apps namespace MUST be copied
  (create-only, same keys), verified, and the apps-namespace copy deleted only
  when Naslos created it; the migration MUST be idempotent, MUST log no
  values, and MUST leave a keys-namespace copy untouched. A copy MUST carry
  the raw Secret bytes (never a decoded/re-encoded round-trip), and an
  apps-namespace copy MUST only be deleted when the keys-namespace copy holds
  every key of it (a differing value is a newer, post-upgrade copy and does not
  block the delete), so a partial write never retires the last complete
  credential copy and a rotated value never strands the old plaintext. Domain / cert-manager credentials MUST stay in the apps
  namespace, because the cert-manager Issuer there references them by name. The API MUST NOT be
  granted Secret access in the release namespace, so proxy/LDAP/Authelia
  secrets stay unreadable. *(ddns migration-planner tests; `audit.sh`
  platform-read Role assertion)*
- **FR-DNS-05** — cert-manager DNS-01 solvers MUST be rendered from the
  registry (with `${secret}` / `${cred.<key>}` substitution), OVH MUST be
  supported (via the OVH cert-manager webhook, since OVH is not a cert-manager
  built-in solver), and the existing `cloudflare`, `rfc2136` and `passthrough`
  output MUST be preserved. OVH MUST support both its DynHost service
  (`mode: dynamic`, username/password, the default) and the signed ZoneDNS API
  (`mode: api`). Domain responses MUST project the `solver` away (only
  `solverConfigured` is reported) and apply the same export-safe filter to
  `providerConfig`. Because those values are write-only, a domain update that
  omits `solver`, `providerConfig` or `credentialsSecret` MUST preserve the
  stored values and validate the effective (stored + submitted) record; an
  explicit empty `solver` MUST clear it only for a provider-rendered solver
  (passthrough still requires one). The UI MUST show that configured state and
  MUST NOT send the solver or redacted values unless the operator edits them.
  *(certs tests: `TestSpecOVH`, `TestSpecCloudflareSolverShape`,
  `TestSpecRFC2136SolverShape`, `TestSpecPassthroughIsUnchanged`;
  `TestOVHDriverDynHostMode`)*
- **FR-DNS-06** — A force-run endpoint (`POST /api/ddns/{id}/run`) MUST exist
  and MUST update the record even when the detected IP is unchanged, bypassing
  the DNS pre-check and the cooldown.
  *(ddns tests: `TestManagerUpdatesWhenDNSDiffersAndRespectsCooldown`)*
- **FR-DNS-07** — The generic `http` driver MUST render operator-supplied
  URL/body templates, including `{{if COND}}...{{else}}...{{end}}` blocks with
  `eq`/`ne` and truthiness, apply the configured authentication, and MUST
  refuse a target that is not a public address (loopback, private, link-local
  or cluster service ranges), so an admin-supplied URL cannot be used as an
  SSRF pivot. Credentials MUST NOT be sent over plaintext `http` unless the
  provider config acknowledges `allowInsecureHttp: true` (audited). Response
  bodies MUST be read with a fixed cap via chunked reads.
  *(ddns tests: `TestHTTPDriverRejectsNonPublicTargets`)*
- **FR-DNS-08** — The provider set MUST include, beyond the cert-manager
  providers, the DDNS providers ported from ddns-updater (`duckdns`, `dynu`,
  `noip`, `freedns`, `namecheap`, `desec`, `spdyn`, `selfhost.de`, `dynv6`,
  `digitalocean`, `godaddy`, `porkbun`) plus the generic custom provider, each
  as YAML where a built-in driver suffices. Every built-in DDNS provider MUST
  resolve to a known driver, and every built-in `http` provider's template MUST
  render for both A and AAAA. *(ddns tests: `TestBuiltinProvidersHaveKnownDrivers`,
  `every_builtin_http_provider_renders_a_and_aaaa`)*

- **FR-DNS-09** — App DNS records MUST be opt-in per domain:
  `appRecordsDdnsEntry` names a non-wildcard DDNS entry, and only domains whose
  provider is `ovh` or `cloudflare` may set it (otherwise 400). Every **Public**
  app (non-empty `subdomain`) on such a domain MUST get a CNAME
  `<subdomain>.<baseDomain>` whose target is the DDNS entry's hostname. Local
  apps MUST NOT get a public record (and an owned CNAME from before the D9
  level model is deleted), and Private apps MUST NEVER get a public CNAME:
  they get only the FR-NB-14 A record to the NetBird IP on the managed domain.
  The API MUST write it with the domain's cert-manager credentials
  (OVH ZoneDNS keys with TTL 0 and an absolute target plus a zone refresh;
  Cloudflare `proxied:false` with TTL auto), resolve the registered zone by
  walking `baseDomain` upward, and reject a target equal to the app hostname.
  Only records the platform created (or adopted because an existing CNAME
  already had the exact target) MUST be updated or deleted; any other record at
  the name MUST be left untouched and reported as a DNS error on the app. DNS
  failures MUST NOT fail install/exposure/uninstall. The record MUST be
  reconciled after install and exposure changes, on startup, when the linked
  DDNS entry or the domain changes, on manual
  `POST /api/apps/{name}/dns/reconcile`, and retried on the catalog-refresh
  cadence while in error; deleting a DDNS entry referenced by a domain MUST be
  a 409. Uninstall, exposure removal and domain removal MUST delete owned
  records. On a rename or domain/provider move the API MUST plan and
  create/update the new record first, then delete the previous owned record; a
  same-name record-type change (for example Private A to Public CNAME) MUST
  delete the owned old record first; an adopted record MUST be marked
  not-owned and MUST never be deleted. A cleanup failure MUST NOT fail the new
  state. Moving an app between Local/Private/Public MUST reconcile both
  records with that saved identity, queueing a failed deletion in
  `pendingCleanup` (FR-NB-13/14). *(dnsrecords tests, apps tests, server
  tests)*

### 3.10 Installer & first-run provisioning (`FR-INSTALL`)

The desktop installer (`Naslos-Installer`, a separate repo) provisions a
freshly-booted Talos node end to end. Naslos-Linux supplies the declarative
artifact — the **install pack** — and the stable interfaces the installer
consumes; the contract is `docs/installer-contract.md`. Engine-side steps are
**[OPEN]** until the installer repo ships them (the pack and chart halves are
implemented here).

- **FR-INSTALL-01** — `make install-pack` MUST build
  `dist/naslos-install-pack-<version>.tar.gz` containing the umbrella chart
  (with vendored subcharts), `values-installer.yaml`, the machine-config
  template, the Cilium manifest, the pinned local-path manifest and the
  schematic, plus a `metadata.json` that pins `talosVersion`, `schematicId`,
  the amd64 ISO URL and a sha256 for every member. *(audit
  `check_install_pack`)*
- **FR-INSTALL-02** — The installer MUST refuse a pack whose `talosVersion` or
  `schematicId` does not match what it was built against. **[OPEN]**
- **FR-INSTALL-03** — `charts/naslos/values-installer.yaml` MUST parameterise
  the image repository base (published `ghcr.io/...`) and MUST NOT reference the
  private VM registry. `helm lint`/`helm template` with it MUST succeed.
- **FR-INSTALL-04** — The machine-config template
  (`bootstrap/installer/naslos-installer.yaml.tmpl`) MUST parameterise the
  node's IPv4 /24 and install disk, MUST NOT reference a private registry, and
  MUST pin `machine.install.image` to
  `factory.talos.dev/metal-installer/<schematicId>:<talosVersion>`, and MUST
  keep the ZFS module, Cilium inline manifest, kube-proxy replacement and
  host-DNS settings. Its Cilium block MUST stay in step with
  `bootstrap/cilium/cilium.yaml`. *(audit `check_install_pack` /
  `render-installer-template.sh --check`)*
- **FR-INSTALL-05** — The chart MUST generate the `naslos-openldap` and
  `naslos-openldap-tls` Secrets when they do not exist and MUST preserve an
  existing Secret's bytes across upgrades (lookup-guarded, no rotation), so a
  bare `helm install` needs no out-of-band step and an upgrade does not re-key
  OpenLDAP. *(audit `check_authelia_ldap_secret`; audit `check_security_rendering`:
  a duplicate-key-rejecting load of the first-install render plus the
  `naslos-openldap-tls` key set and CA-equality assertions)*
- **FR-INSTALL-06** — The installer MUST create the first administrator through
  the existing owner-gated `POST /api/users`, from inside the `naslos-terminal`
  pod (reading the `naslos-proxy` Secret and sending `Remote-User` /
  `Remote-Groups` / `X-Naslos-Proxy-Secret`); it MUST NOT add a new auth
  surface. **[OPEN]**
- **FR-INSTALL-07** — After creating the admin, the installer MUST set up a
  second factor and show the `otpauth://` URI and its base32 secret. A device
  created with `authelia storage user totp generate` MUST be accepted at the
  portal without web enrolment. **[OPEN — spike: validate CLI-generated TOTP
  login on the live VM]**
- **FR-INSTALL-08** — The installer MUST write a recovery ZIP with
  `talosconfig`, `controlplane.yaml`, the Talos secrets bundle, `kubeconfig`,
  the schematic, the ISO URL + checksum and a README. It MUST NOT contain the
  admin password, and MUST warn that `/var/lib/naslos/buddy-identity.json` is
  the backup KEK and must be kept offline. **[OPEN]**
- **FR-INSTALL-09** — The installer MUST persist its state and MUST refuse to
  regenerate Talos PKI against an already-installed node (mirroring the
  `bootstrap-vm` / `WIPE_STATE` guard). **[OPEN]**
- **FR-INSTALL-10** — Adding the chosen name to the local resolver MUST be
  opt-in, MUST use OS privilege elevation, MUST rewrite only its own marked
  entry, and MUST always show the exact hosts line/DNS record as a fallback.
  **[OPEN]**
- **FR-INSTALL-11** — The engine MUST define all command arguments itself
  (Talos is immutable and has no shell) and MUST NOT expose arbitrary shell
  input to the node (SEC-1). **[OPEN]**
- **FR-INSTALL-12** — The engine MUST stream step progress as newline-delimited
  JSON on stdout, ending in a `done` or `error` event; the shell MUST render a
  progress bar and MUST be able to cancel by killing the child. **[OPEN]**
- **FR-INSTALL-13** — a released pack (`vX.Y.Z`) MUST pin each of the 9 chart
  images (`api`, `agent`, `ui`, `samba`, `nfs`, `terminal`, `openldap`, `vmd`, `files`)
  by digest to the public registry (`ghcr.io/aessemops/naslos-*`), and the tag
  workflow MUST publish those images before it builds the pack, so a pack never
  references an unpublished image. The `naslos-files` image, its digest and
  stale maps, the fixed image count in `scripts/audit.sh` and the
  installer-contract image list MUST stay in step. The digest MUST win over the
  tag (VER-2), and the pack build MUST fail closed when a chart image has no
  digest. *(audit `check_image_digest_render` /
  `check_pack_digest_pinning`; workflow `.github/workflows/release.yml`)*
- **FR-INSTALL-14** — Build inputs MUST be pinned: every Dockerfile base image
  and both `bootstrap/local-path` images by `tag@sha256:…`, every GitHub Action
  by commit SHA, and `scripts/check-release-version.sh` MUST parse every
  `image`/`provisionerImage` reference in `values.yaml`,
  `values-installer.yaml` and `values-vm.yaml`, including `@sha256:` and
  `image.digest` forms (a naslos tag must equal `appVersion`; an unpinned image
  fails). A `vX.Y.Z` release tag MUST point at a commit already on `master`.
  *(audit `check-release-version.sh 0.7.0`; workflow
  `.github/workflows/release.yml` guard)*
- **FR-INSTALL-15** — `helm uninstall` MUST keep the platform namespace, the
  `naslos-shares-config` state claim (Buddy identity, VM records, config) and
  the `naslos-openldap-backups` claim; deleting them is a separate operator
  action. *(audit `check_security_rendering` keep assertions)*

### 3.11 System upgrades (`FR-UPD`)

A node installed from an installer pack can be upgraded from the web UI. A
`make install-vm` deployment is explicitly not web-upgradable.

- **FR-UPD-01** — The pack's `values-installer.yaml` MUST carry
  `release.{profile,naslosVersion,chartVersion,talosVersion,schematicId,kubernetesVersion}`
  and `metadata.json` MUST carry `kubernetesVersion`. The chart MUST render the
  facts as API env vars. Without `release.profile == "installer"` the API MUST
  report `upgradable: false` and MUST refuse every operation (`412`).
- **FR-UPD-02** — The API MUST check the newest strict `vX.Y.Z` GitHub release
  (or a configured mirror), MUST download the pack and its `.sha256`, MUST
  verify the tarball sha256 and every member checksum, and MUST cache nothing
  that fails. The source is `system.updates.source`. Pack and signature URLs
  MUST be `https` and their host MUST be the update source or a GitHub asset
  host; the download MUST be capped (512 MiB). When the release publishes
  `<pack>.sig`, it MUST verify against `SYSTEM_UPDATES_PACK_PUBKEY` (Ed25519);
  when a key is configured but the release is unsigned, the candidate MUST be
  rejected. The Job MUST re-verify the sha256 (and the signature when passed)
  before extraction, and `--version`/`--from` MUST be strict semver.
  *(tests: `pack_urls_are_https_and_host_allowlisted`,
  `pack_signature_roundtrip_and_tamper`)*
- **FR-UPD-03** — The API MUST offer the newest release whose `talosVersion` and
  `kubernetesVersion` are each at most one minor ahead of the running versions,
  MUST name the blocking reason otherwise, and MUST block a Naslos upgrade while
  the node's Talos/Kubernetes differ from the current release's pins.
- **FR-UPD-04** — Operations MUST run in order **Naslos → Talos → Kubernetes**,
  one at a time, each pinned by the installed release. The API MUST return
  `409` while an operation, app job or Buddy job is running, and `412` when a
  precondition fails (profile, order, stepping, pool health). When the node
  already runs the newest release but Talos or Kubernetes still lag that
  release's pins, the API MUST still offer the installed release as the
  candidate so the remaining ordered steps can be completed.
- **FR-UPD-05** — Each operation MUST be an in-cluster Job running
  `naslos-upgrade` with ServiceAccount `naslos-upgrader`; the Naslos operation
  MUST run the image pinned by the target pack, while the Talos and Kubernetes
  operations use the current image. The Job MUST take an etcd snapshot before
  changing the node.
- **FR-UPD-06** — A Naslos upgrade MUST rebuild only the installer's override
  keys from the current release, MUST `helm upgrade --reset-values` from the
  new pack, MUST force server-side apply conflicts (`--force-conflicts`) so a
  release first installed by the desktop engine can be upgraded by the
  in-cluster Helm CLI, MUST verify the running images against the pack's
  digests, and MUST roll back to the previous Helm revision on failure. The
  workload readiness window MUST cover the Authelia LDAP startup backoff (at
  least ten minutes) before a timeout rolls the release back. A
  failed command MUST report the end of stderr: Helm prints a PodSecurity
  warning per workload before the actionable error. A Talos upgrade MUST
  detect the A/B rollback after reboot. A Kubernetes upgrade MUST dry-run first
  and report that it has no automatic rollback.
- **FR-UPD-07** — A `ValidatingAdmissionPolicy` MUST reject any pod using the
  `naslos-upgrader` ServiceAccount unless every container runs exactly one
  `ghcr.io/aessemops/naslos-api@sha256:` container with the `naslos-upgrade`
  entrypoint, only the documented operation flags and NASLOS_/HELM_/TALOS_ env
  names, only the `tmp`/`talosconfig`/`state` volumes (no hostPath or subPath),
  and a fixed non-root (`65532`), no-privilege-escalation, read-only-root,
  `ALL`-dropped, RuntimeDefault-seccomp pod. *(audit `check_security_rendering`)*
- **FR-UPD-08** — The status/lock MUST live in the
  `naslos-system-operation` ConfigMap (`phase`, `steps`, timestamps, result)
  and MUST survive API restarts and node reboots. The API's RBAC MUST be
  limited to the operation Jobs, their pods/logs and that ConfigMap. A Job that
  reached a terminal condition (`Complete`, `SuccessCriteriaMet` with no active
  pod, `Failed`, `FailureTarget`) or whose completed pod is only in
  `uncountedTerminatedPods` MUST NOT keep the lock, even when Kubernetes did
  not record `status.succeeded`/`failed`. *(tests:
  `system::tests::an_uncounted_succeeded_pod_alone_is_terminal`,
  `system::tests::a_finished_job_with_an_uncounted_pod_is_terminal`,
  `system::tests::job_phase_reads_counts_and_conditions`)*
- **FR-UPD-09** — The API MUST expose admin-only `GET /api/system/version`,
  `GET|POST /api/system/updates[/check]`,
  `POST /api/system/operations` and `GET /api/system/operations/current`.
  A reboot (`POST /api/system/reboot`) and an operation start
  (`POST /api/system/operations`) MUST return `409` while an app job, a Buddy
  send job, a cloud job, a local streaming replication job or a synchronous
  Buddy restore is in flight, naming the blocking activity. *(tests:
  `server::system::tests::reboot_refuses_while_a_replication_job_is_running`,
  `server::system::tests::reboot_allows_after_the_replication_job_finished`,
  `server::system::tests::reboot_refuses_while_a_buddy_restore_is_running`,
  `server::system::tests::reboot_allows_after_the_buddy_restore_finished`,
  `server::system::tests::upgrade_refuses_while_a_replication_job_is_running`,
  `server::system::tests::upgrade_allows_after_the_replication_job_finished`,
  `server::system::tests::upgrade_refuses_while_a_buddy_restore_is_running`,
  `server::system::tests::upgrade_allows_after_the_buddy_restore_finished`)*
- **FR-UPD-10** — The UI MUST show the version table, the available release and
  notes link, the three ordered actions with disabled reasons, typed-version
  confirmation dialogs (the Talos one warning about downtime), a progress panel
  that keeps polling through the reboot, and an update badge. The release-notes
  link MUST render only when `notesUrl` is an absolute `https://` URL.

### 3.12 Host network configuration (`FR-NET`)

Day-2 host networking is edited through the API and the UI, not by hand-editing
the machine config. Talos remains the single source of truth; the API persists
only the in-flight change and the previous config snapshot.

- **FR-NET-01** — The API MUST expose the node's inventory on
  `GET /api/network`: hostname (value and source), resolver mode (inherited or
  explicit), every physical (`ether`) link with its live addresses, MTU, speed,
  duplex, ring/WOL features, and the effective per-link addressing, routes and
  MTU from the machine config. Loopback, VLAN, bond and bridge links are not
  editable.
- **FR-NET-02** — A change MUST be validated server-side before any patch is
  written: the link must be an existing physical link; a static change needs
  1–4 unicast, non-loopback, non-link-local, non-multicast, non-unspecified CIDR
  addresses with a valid prefix; a gateway must be unicast, inside one of the
  configured subnets and distinct from every configured address; MTU must be
  576–9216 and below 1280 only with explicit confirmation; DNS lists are 1–3
  nameservers and at most 6 DNS-1123 search domains. The API MUST return `409`
  while another change is pending or a system upgrade operation is running.
- **FR-NET-03** — A change MUST be applied with `talosctl patch machineconfig
  --mode=try` after a certSANs union patch, verified at the target address,
  confirmed with a genuinely different certSANs update, and reverted to the
  saved full config if it does not verify inside the guard window. A pending
  record MUST survive an API restart: on boot the watchdog either continues or
  reverts it, and MUST never leave a dead pending record that blocks later
  changes. An operator revert MUST win over an in-flight confirmation.
- **FR-NET-04** — The node hostname MUST be read-only in this surface, with the
  install-time explanation that the stable auto hostname stays authoritative and
  that renaming would break local-path volume node affinity.
- **FR-NET-05** — The install path MUST stay DHCP with an auto hostname. Static
  addressing, custom DNS and MTU are runtime day-2 operations, not installer
  fields.
- **FR-NET-06** — A static address outside the current kubelet subnets MUST be
  added to `KubeNodeConfig.nodeIP.validSubnets` in the same change. A legacy
  `machine.network.interfaces` entry for the edited link MUST be removed in
  the same patch. `ResolverConfig.hostDNS` MUST be preserved by every resolver
  patch. After an MTU change is confirmed the API MUST restart the CNI so it
  re-detects the interface MTU.

### 3.13 Virtual machines (`FR-VMT`)

Naslos 0.4 ships a first-party hypervisor: a QEMU/KVM supervisor pod
(`naslos-vmd`) reconciles VMs on the node while the API stays the brain —
the exact shares pattern: the API validates, persists records
(`vms.json` on the state PVC) and pushes the whole desired state; vmd
diffs it against the running QEMU processes and starts/stops/recreates as
needed. The agent remains the only ZFS writer: VM datasets
(`<pool>/vms/<name>`) are created/destroyed through the existing agent
dataset APIs, so `make install-vm` on a clean node reproduces everything.
KubeVirt was rejected for this (Kubernetes 1.37 vs KubeVirt support skew,
bare-metal K8s required) and libvirt/Incus for daemon weight; the supervisor
is ~3k lines of audited Rust (see `.kilo/plans/…-qemu-hypervisor.md`).

- **FR-VMT-01** — The node's virtualization capabilities MUST be reported on
  `GET /api/virt/capabilities`: KVM availability, CPU model, nested
  virtualization, the physical NIC list, and the `secureBoot`/`tpm` firmware
  and emulator availability flags (FR-VMT-12, FR-VMT-13). The UI MUST surface a
  missing-KVM banner; a pre-0.4 node (no supervisor) must render the page with
  a clear message, never a crash.
- **FR-VMT-02** — VM creation MUST be validated server-side before any host
  change: DNS-1123 name, pool existence, vCPU/memory/disk ranges, unique
  host ports across all VMs, firmware/disk-format/bus enums, the UEFI-only
  `secureBoot` flag (FR-VMT-12), the network mode and, for `lan`, the bridge
  allow-list (FR-VMT-04), library references (`isos/<file>`), and cloud-init fields
  (hostname, POSIX user, ≤20 SSH public keys, no passwords). vmd MUST
  re-validate the same rules before building any QEMU command line (SEC-1: no
  unvalidated string ever reaches `exec`).
- **FR-VMT-03** — A VM's dataset MUST be a child of its pool
  (`<pool>/vms/<name>`) with `quota` equal to the declared disk size, created
  through the agent; the first start creates the disk image blank (`qcow2`
  sparse by default, `raw` optional) or seeds it from a library cloud image
  and resizes it to the declared size. `disk.format`, `disk.bus`,
  `disk.sourceImage` and `pool` MUST be immutable after creation, and a
  `sizeGB` change MUST be refused (`409`) until a supervisor resize API
  (qemu-img resize plus a dataset quota change) exists. Deleting a VM MUST
  require `confirm=<name>`, MUST refuse while the VM is not positively
  reported `stopped`, MUST fail closed (`503` when vmd is absent, `502` when
  its live report is unreadable) and MUST serialize with start/stop/restore
  through a per-VM lifecycle lock; it destroys the dataset only after the
  record is removed, restoring the record if the destroy fails. The UI MUST
  ask the operator to type the VM name before sending that request.
- **FR-VMT-04** — VM networking has two modes. `nat` (the default) is QEMU
  slirp with per-VM editable TCP port forwards exposed on the node. `lan`
  attaches the guest's NIC to a **pre-existing** host bridge and is the only
  mode in which a guest obtains its own address on the physical network; it
  MUST be opt-in per VM and MUST require a bridge that the node operator has
  configured outside Naslos (a Talos `BridgeConfig` document; Naslos and the
  supervisor MUST NOT create, modify or delete host links). In `lan` mode the
  record MUST carry `net.nic` naming a bridge on the supervisor's configured
  allow-list, port forwards MUST be rejected (`422`), and the supervisor MUST
  refuse a bridge that is not in the allow-list or does not exist as a bridge
  link (`409`). In `nat` mode the record MUST NOT carry `net.nic`: a request
  that does is rejected (`422`), and a switch back to `nat` clears the stored
  value, so an optional field can never be inert in one mode and meaningful in
  the other. The guest's stable name-derived MAC MUST be preserved in both
  modes. A `lan` VM is a peer of the physical network: the UI MUST warn that
  it is outside Traefik/Authelia, that it can reach other LAN hosts, and that
  any hostNetwork listener on the node is reachable from it. The default
  install path MUST NOT create a bridge and MUST remain `nat`-only; enabling a
  bridge is a node-level network change with its own release note, runbook
  (console access, `--mode=try` with a widened timeout, saved config,
  maintenance ISO) and drill. A future implementer MUST NOT revive the removed
  macvtap path unchanged: its capability probe created a throwaway macvtap
  linked to `lo` (a false negative on kernels that do have macvtap), and the
  device was created without the guest's stable MAC, so macvtap's ingress
  filter dropped unicast to the guest. *(design:
  [`docs/vm-lan-bridge.md`](vm-lan-bridge.md))*
- **FR-VMT-04a** — `GET /api/virt/capabilities` MUST report the usable LAN
  bridges (`bridges: [{name, members, mtu, up}]`) and whether LAN mode is
  available (`lanReady`). A node with no configured bridge MUST report
  `lanReady: false`; the UI MUST disable LAN mode with the reason instead of
  failing at save time, and the API MUST NOT accept `mode: "lan"` on such a
  node (fail closed `503` when the supervisor is unreachable, `409` naming the
  configured bridges when the requested bridge is not usable).
- **FR-VMT-04b** — The supervisor MUST attach a `lan` guest through a
  deny-by-default mechanism whose allowed bridge set is fixed at configure time
  (not taken from the API request): QEMU's bridge backend with
  `qemu-bridge-helper` and a root-owned `bridge.conf` naming only the configured
  bridges, or an equivalent that creates the tap itself and passes it to QEMU by
  fd. The guest's stable MAC MUST be presented by the QEMU device; a host-side
  tap MAC MUST NOT be used as the guest's identity. A tap name the supervisor
  chooses MUST be at most 15 characters, derived from the VM name by a bounded
  function (not by concatenating it), and MUST be unique across VMs. The bridge
  name MUST be validated (length, character set, no path separators) and MUST
  match the allow-list before it reaches any process argument. The pod MUST
  remain `privileged` in the privileged workload namespace; LAN mode MUST NOT add
  host PID/IPC, a service-account token or any port/Service on the LAN, and any
  missing `/dev/net/tun` node MUST be created only in a pod-local mount (never
  by writing the host `/dev`); capabilities MUST NOT probe or create it when no
  bridge is configured.
- **FR-VMT-04c** — When the bridge is the node's management uplink, the change
  MUST be delivered as a machine-config patch that (a) removes the legacy
  `machine.network.interfaces` entry for that link in the same patch, (b) pins
  the bridge hardware address to the uplink's MAC so the DHCP lease and node
  address are preserved, (c) runs with `--mode=try` and a timeout no shorter than
  the verified bring-up time, (d) is applied only with console access available
  and a saved previous config plus a maintenance ISO, and (e) is confirmed with a
  genuinely different configuration update, never a reboot. `KubeNodeConfig.nodeIP.validSubnets`
  MUST cover the address the kubelet picks, per FR-NET-06.
- **FR-VMT-04d** — The installer pack MAY carry an optional machine-config
  member (`machine-config/vm-lan-bridge.yaml`) that creates a VM bridge (a
  bridge with no address on a dedicated second NIC or a VLAN sub-interface).
  The default install path MUST NOT apply it and MUST NOT create a bridge: the
  base `machine-config/naslos-installer.yaml.tmpl` and its three placeholders
  MUST remain unchanged, and applying the optional member MUST require an
  explicit operator opt-in recorded in the pack/installer contract (the
  primary-uplink variant stays a day-2 runbook with FR-VMT-04c's safeguards,
  never a pack-applied member). A routine Helm upgrade or web upgrade MUST
  never re-render link documents.
- **FR-VMT-04e** — Documentation: the bridge design, the option matrix (second
  NIC / VLAN / primary uplink), the rollout and revert runbook, and the isolation
  consequences MUST be documented and kept current
  (`docs/vm-lan-bridge.md`, `docs/vm-parity.md`, `docs/virtual-machines.md`,
  `docs/deployment.md`). Acceptance drill **[OPEN]**: the drill (guest receives a
  DHCP lease from the LAN router, node and UI stay reachable, NAT unaffected,
  revert works) MUST be recorded with evidence before the requirement leaves
  `[OPEN]`.
- **FR-VMT-05** — Boot media: an install ISO attaches as a CD-ROM from the
  per-pool image library (`<pool>/vms/isos`). UEFI (OVMF, with a per-VM
  writable vars copy) is the default firmware; BIOS (SeaBIOS) remains a
  select option for legacy guests. The `sata` bus option maps to the q35
  built-in AHCI controller (Windows guests without virtio drivers).
- **FR-VMT-06** — cloud-init (NoCloud): the seed MUST carry only hostname,
  user and SSH public keys; password authentication MUST be disabled in the
  seed (`ssh_pwauth: false`, `lock_passwd: true`). Seeds are regenerated on
  every start; the instance-id changes with the seed content so an edited
  seed re-runs on the next boot.
- **FR-VMT-07** — The image library MUST support (a) browser upload in
  chunks, relays to the supervisor without landing the file in API memory,
  (b) server-side URL import restricted to public http(s) targets — the
  FR-DNS-07 SSRF guard (redirects re-validated hop by hop, connection pinned
  to the vetted address), optional sha256 verification — and (c) delete.
  A retried browser upload MUST resume at the last offset the supervisor
  confirmed; when the partial upload no longer exists the UI MUST say so and
  restart from zero. Replacing an existing library image MUST require an
  explicit confirmation equal to the image name (`confirm=<name>` on upload,
  a `confirm` field on import), and a replacement or delete MUST be refused
  while a running or starting VM attaches the image. The library lives at
  `<pool>/vms/isos`, flat file names only.
- **FR-VMT-08** — The console MUST be reachable from the browser:
  `GET /api/ws/vm/{name}/vnc` (plain GET) is a preflight returning the VNC
  port, the per-boot VNC password and `ready to attach`; the same route with
  a websocket upgrade bridges RFB bytes through an authenticated vmd tunnel
  to QEMU's loopback VNC listener (noVNC client, `@novnc/novnc`). The bridge
  MUST enforce a strict origin policy:
  the browser `Origin` must be exactly the HTTPS authority of the request's own `Host` (port included); HTTP and
  SSO/base-domain expansion are refused — plus finite session caps (max
  session, idle timeout, concurrent session semaphore) and a per-VM attach
  rate limit. Every console session MUST be audited (begin/end) and MUST be
  refused while the audit log is degraded. The credentials MUST appear only
  in the preflight response, never in list/detail payloads. The noVNC client
  MUST abort an in-flight preflight when the drawer closes or a disconnect is
  requested and MUST NOT attach the console after unmount.
- **FR-VMT-09** — Snapshots MUST be ordinary ZFS snapshots of the VM dataset
  (created/listed via the agent, crash-consistent while the VM runs, backed
  up by Buddy like any dataset). Restore MUST require `confirm=<name>`, MUST
  fail closed when vmd is absent or its live report is unreadable, MUST
  refuse any VM not positively reported `stopped`, and MUST roll the dataset
  back (`zfs rollback -r`, deleting newer snapshots). The response and the
  UI MUST state that the rollback destroys newer snapshots and every change
  written after the target. The UI MUST ask the operator to type the VM name
  before sending the restore request. A failed snapshot listing MUST render
  an error with a retry in that section, not the empty state.
- **FR-VMT-10** — `state` MUST be derived live from the supervisor, never
  persisted. The API MUST push the desired config at its own startup with
  `desired=running` for autostart-marked VMs (pod restart = VM restart for
  autostart VMs), and the supervisor MUST wait (bounded) for a fresh VM's
  dataset mountpoint to appear before starting (the mount-propagation trap).
  Failed starts and unexpected exits MUST raise ntfy events (`vm_failed`,
  `vm_exited_unexpected`, notifications the owner enables explicitly).
- **FR-VMT-11** — The console channel and the supervisor API MUST be
  authenticated and TLS-protected exactly like the agent (NAS-002/PF-M5):
  chart-generated token Secret, chart-generated CA + server certificate,
  bearer-token check on every route but the health probe, no plaintext
  opt-out short of an explicit `VMD_ALLOW_PLAINTEXT=1` for development. The
  QEMU VNC listener MUST be password-protected (the password is set over
  QMP per boot and handed to the browser only through the owner-gated
  preflight) and MUST bind loopback only (`127.0.0.1`), never `0.0.0.0`: the
  console is reached only through the API bridge, which MUST tunnel RFB over
  an authenticated route on vmd's existing TLS listener (bearer token, target
  port restricted to the configured VNC display range). The vmd pod may use
  hostNetwork for NAT forwards but MUST NOT publish a VNC port/Service, enable
  host PID/IPC or mount a service-account token. A failure to generate the
  per-boot password MUST fail the start closed. *(WP-03 vmd bind test; chart
  audit `check_security_rendering`)*
- **FR-VMT-12** — Secure Boot MUST be an optional per-VM flag
  (`secureBoot`, default `false`) and MUST be valid only with UEFI firmware.
  The supervisor MUST boot a Secure Boot guest with the OVMF `*.secboot.fd`
  code image, a distinct per-VM NVRAM file initialized from a key-enrolled
  vars template (`*.ms.fd`, or a distro `*.secboot.fd` vars template),
  `smm=on`, and the secure pflash/ICH9 S3 options the edk2 reference command
  line requires. It MUST never fall back to the plain UEFI pair (a VM created
  with `secureBoot=false` keeps its old `vars.fd`; enabling the flag uses
  `vars.secboot.fd`). The capabilities report MUST expose
  `secureBoot: bool`; a vmd image without the Secure Boot pair MUST report
  `false` and MUST refuse to start a VM that requests the flag. Toggling the
  flag MUST recreate a running VM's QEMU process.
- **FR-VMT-13** — TPM 2.0 MUST be an optional per-VM flag (`tpm`, default
  `false`) and MUST be valid only with UEFI firmware. The vmd image MUST ship
  `swtpm`/`swtpm-tools` (Debian bookworm) with their credits. vmd MUST
  supervise one `swtpm socket --tpm2 --tpmstate dir=<vm-dir>/tpm --ctrl
  type=unixio,path=<sock>` process per TPM-enabled VM, started before QEMU and
  stopped with it (`kill_on_drop`), with its state directory under the VM
  dataset so ZFS snapshots capture it and deleting the dataset deletes it.
  The rendered command line MUST carry `-chardev socket,id=chrtpm,… -tpmdev
  emulator,id=tpm0,chardev=chrtpm -device tpm-crb,tpmdev=tpm0`. The
  capabilities report MUST expose `tpm: bool`; a vmd image without `swtpm`
  MUST report `false` and MUST refuse to start a VM that requests the flag.
  Toggling the flag MUST recreate a running VM's QEMU process. See
  `docs/virtual-machines.md`.
- **FR-VMT-14** — Disk import/export MUST use a fixed format allow-list
  (`qcow2`, `raw`, `vmdk`, `vdi`, `vhdx` in; `qcow2`/`raw` out), probe the
  source with `qemu-img info --output=json`, refuse a source with a backing
  file, convert through a temporary file inside the VM dataset, verify the
  source's virtual size against the declared disk size and dataset quota,
  fsync/atomically rename, and clean up the temporary file on failure. Import
  reads a library file (`isos/<file>`) populated through the existing chunked
  upload / URL-import path; export requires the VM `stopped` and streams the
  converted disk to an owner-gated download. The output format MUST NOT be
  caller-controlled (it is the record's `disk.format`, or `qcow2`/`raw` for
  export) and `qemu-img` MUST NOT run on a running VM's disk. See
  `docs/virtual-machines.md`.
- **FR-VMT-15** — PCIe/USB/GPU passthrough **[OPEN]**: a per-VM device record
  limited to allow-listed host devices (PCI address/vendor-device or USB
  allow-list, never an arbitrary host path), a Talos device-plugin/`vfio-pci`
  path, exclusive device reset on stop, and a mandatory security review before
  any privileged device mount. Snapshots/rollback MUST reject or explicitly
  exclude passed-through device state. No implementation exists; see
  `docs/vm-parity.md`.

### 3.14 MCP server (`FR-MCP`)

Naslos 0.4.4 ships a first-party MCP (Model Context Protocol) endpoint: a
Streamable HTTP server **inside the existing `naslos-api` pod** — no new
image, Service, deployment or NetworkPolicy — that exposes the API's
owner routes to AI assistants and other programmatic clients through
scoped bearer tokens. Traefik routes `Host(apex) && (Path('/mcp') ||
PathPrefix('/mcp/'))` to the API without the Authelia forwardAuth (a
programmatic client cannot complete an interactive 2FA login); the
matching Authelia bypass (`^/mcp(/.*)?$`) lives next to the buddy bypass,
and the API's own guard keeps SEC-10 in force. The exact-match pair means
a path like `/mcpfoo` never matches the route or the bypass, so nothing
outside the MCP endpoint shares its unauthenticated posture. See
`docs/mcp.md` for the operator guide.

- **FR-MCP-01** — The endpoint MUST be off by default: state persists in
  `mcp.json` on the state PVC (`MCP_CONFIG`), the admin toggle is
  `PUT /api/mcp {enabled}`, and a disabled install answers `/mcp` with 404
  so the surface is not advertised. `mcp.available` in the chart only gates
  routing and the bypass (a chart-level kill switch for locked-down
  installs).
- **FR-MCP-02** — Tokens: `POST /api/mcp/tokens` (owner route, SEC-10 +
  admin) creates a token `{name, scope, expiresInDays?}`; the response
  shows the plaintext exactly once and every other view (Settings UI,
  `GET /api/mcp`) omits both the plaintext and the hash. Tokens verify by
  SHA-256 hash with constant-time comparison, may expire, and revoke via
  `DELETE /api/mcp/tokens/{id}`. `expiresInDays` MUST fit a `DateTime`
  (`try_days` + `checked_add_signed`); a stored `expiresAt` that cannot be
  parsed is treated as expired. New tokens default to the `read` scope:
  a `full` token is an administrator without 2FA. *(SEC-17)*
- **FR-MCP-03** — Scopes: every tool declares `read` < `write` < `full`.
  `tools/list` MUST only list the tools the calling token's scope allows,
  and `tools/call` MUST re-check the scope (a client can call an unlisted
  tool). Every tool reachable at `write` MUST be on the reviewed allowlist
  (`WRITE_ALLOWLIST` in `rust/api/src/mcp/tools/mod.rs`); identity,
  credential, trust-enrollment and arbitrary-egress tools MUST be `full`
  (`FULL_ONLY_TOOLS`), so a `write` token cannot create/update users,
  passwords or groups or enroll a Buddy peer. **Breaking change (0.7.1):
  existing `write` tokens must be reissued as `full` for that access.**
  Refusals return tool errors the caller's LLM can read, never a
  protocol-level failure. *(tests:
  `every_write_tool_is_on_the_reviewed_allowlist`,
  `identity_credential_and_egress_tools_are_full`,
  `write_token_cannot_create_or_update_identities`)*
- **FR-MCP-04** — Destructive (full-scope) tools MUST require a `confirm`
  argument equal to the resolved target (the same resolved value used in
  the path or query, never a second lookup), checked before any dispatch.
  A missing or empty target MUST be refused, never treated as "no check
  needed". `buddy_identity_create` with `{"replace": true}` MUST require the
  literal `confirm: "replace"`. The `initialize` instructions MUST state the
  rule. *(tests: `destructive_tools_refuse_an_empty_target`,
  `replacing_the_buddy_identity_requires_the_literal_confirm`)*
- **FR-MCP-05** — Tool dispatch MUST call the real handlers through the
  same router surface `build_router` mounts (split into `owner_routes()`
  and `user_routes()`), with a synthetic `mcp:<token>` identity whose role
  is the token scope's role (`read` → read-only, `write` → operator,
  `full` → admin) injected per call — the internal router is never
  reachable from the HTTP listener. Tools get API behavior for free: validation, JSON error
  bodies, and 503 for absent subsystems; the registry stays a declarative
  table plus one dispatcher. *(contract tests:
  `every_registry_tool_matches_a_real_route`,
  `every_route_answers_401_without_the_proxy_secret`,
  `every_owner_route_is_403_for_non_admins`,
  `internal_router_answers_with_a_synthetic_identity_and_hides_public_routes`)*
- **FR-MCP-06** — The server MUST be stateless (Streamable HTTP,
  `json_response` preferred, no session store): one API replica today, but
  a stateful session would silently break the day a second replica
  exists. Resources and prompts are out of scope for v1; `tools` is the
  only advertised capability.
- **FR-MCP-07** — Every `tools/call` MUST be audited: a structured log
  line (`mcp_tool_call`, token name, tool, scope, status, duration) plus
  an in-memory per-token ring buffer (newest 50 across tokens) surfaced at
  `GET /api/mcp`. Arguments are NEVER logged or recorded — tool bodies can
  carry passwords, secrets and tokens.

### 3.15 System config export/import (`FR-CFG`)

The owner can download a versioned snapshot of the declarative configuration
(not the data) to keep beside a backup, and restore it through a dry-run plan
followed by an explicit apply. The export is deliberately a **projection**:
every section is written through an explicit allow-listed struct, so a newly
added store field cannot leak by accident. Import consumes only that same
strict envelope, never deletes records, never injects credentials and never
installs apps; the app section is reported as skipped with the reinstall
follow-up.

- **FR-CFG-01** — `GET /api/system/config/export` MUST be an admin-only owner
  route that returns a JSON download with `kind: "naslos-config-export"`,
  `schemaVersion: 1`, a UTC `generatedAt`, the `naslosVersion` and the
  `baseDomain`, plus the `shares`, `storageSchedules`, `buddySchedules`,
  `cloudDestinations`, `cloudSchedules`, `domains`, `ddnsEntries`, `apps` and
  `datasetRegistry` sections. It MUST also carry `fullRestore: false` and a
  non-empty `backupGaps` naming the out-of-band material (encrypted dataset
  keys, provider credentials, secret app values, Buddy identity/KEK) that the
  export does not contain, so no reader can mistake it for a disaster-recovery
  snapshot (FR-CFG-05, FR-ENC-10). The response
  MUST carry a `Content-Disposition` attachment filename and
  `Cache-Control: no-store`. *(config export tests:
  `export_shape_uses_an_allow_list_and_deterministic_arrays`,
  `absent_subsystems_export_empty_arrays_not_null`; contract test:
  `config_export_requires_an_admin_and_emits_the_versioned_shape`)*
- **FR-CFG-02** — The export MUST include only declarative fields: no runtime
  state (`lastRun`, `lastResult`, `lastError`, `nextRun`,
  `receiverResults`, `destinationResults`, `hasAccessKey`/`hasSecretKey`/
  `hasSessionToken`, `conditionalCreate`), no server-owned timestamps and no
  derived data. Every
  section MUST be an array (never `null`), including when its subsystem is
  unavailable, and store order MUST be deterministic. App values MUST have the
  catalog's secret-marked keys removed at any depth (reported in
  `redactedKeys`); when the catalog cannot be read, the app's whole `values`
  object MUST be omitted with `valuesOmitted: true` rather than exported
  unredacted. *(config export tests:
  `app_values_are_omitted_without_a_catalog`,
  `export_shape_uses_an_allow_list_and_deterministic_arrays`)*
- **FR-CFG-03** — The export MUST NOT contain passwords, API tokens, ntfy
  tokens, DDNS/domain/cloud credential values or Secret names,
  `credentialFields`, cloud access keys/session tokens, dataset raw keys,
  rendered cert-manager `solver` objects, TLS private keys, Buddy identities,
  peer keys, KEKs, or any Kubernetes Secret data. It MUST NOT read a
  Kubernetes Secret or the Buddy identity/KEK file at all. Free-form value and
  provider-config keys that look like credentials (`password`, `passwd`,
  `secret`, `token`, `credential`, `privateKey`, `apiKey`, `kek`) MUST be
  removed even when a provider schema forgets to mark them. Domain and DDNS
  `providerConfig` MUST be projected to the keys the provider schema declares
  non-secret; unknown keys and free-form value templates that can embed a
  credential (the generic DDNS `updateUrl`/`body`) MUST be omitted, and a
  provider with no loaded definition MUST export an empty config.
  *(config export tests: `secret_material_is_never_exported`,
  `every_free_form_key_in_the_payload_is_allow_listed`)*
- **FR-CFG-04** — `POST /api/system/config/import` MUST accept only the
  `naslos-config-export` envelope with `schemaVersion: 1` (a newer or older
  version is rejected), reject unknown top-level or record fields and any
  credential-shaped key rather than ignoring them, and default to a dry-run
  report. Applying MUST require the explicit `?apply=true&confirm=apply`
  confirmation and MUST return a per-section report of created, updated,
  unchanged, skipped and failed entries with the changed field names. Import
  MUST ignore exported IDs and match an existing record by its natural key
  (share name, schedule kind + dataset/pool, buddy dataset + source, cloud
  endpoint + bucket + prefix, cloud dataset + destination set, provider + zone
  + record + type, base domain, or dataset name); new records get
  server-generated IDs. Imported cloud destinations are created without
  credentials and are listed in the top-level `requiresCredentials`; the
  operator re-enters them with `PUT /api/cloud/destinations/{id}`. It MUST never delete a record absent from the import,
  never overwrite a credential Secret, and never write a Secret, TLS key, Buddy
  identity/KEK, token or other credential. A referenced DDNS entry MUST be
  remapped to the server's ID even when the domain would otherwise be
  unchanged; in every section, an ambiguous existing match or a second imported
  record with the same natural key MUST be reported `skipped` (the first record
  wins) rather than aborting the whole import or being guessed at; a legacy AFP
  share MUST be reported skipped; a provider change MUST clear the previous
  provider's credential Secret and request re-entry; and an entry whose
  credentials were removed is imported without them with a report note to
  re-enter them through the existing endpoint. When the agent is reachable,
  share paths, dataset/pool targets and registered dataset paths MUST be
  revalidated read-only against the node, share paths MUST be validated again
  under the share lock immediately before create/update, and the Buddy receive
  store and its parent paths MUST be refused as app datasets. A configured but
  unreachable agent MUST NOT silently degrade: the report MUST carry a warning
  and `structuralOnly: true` (an absent agent validates structurally and says
  so). Imported snapshot schedules MUST pass the same one-enabled-schedule
  overlap guard against both the persisted store and the schedules earlier in
  the same plan. After a domain upsert, import MUST run the same certificate
  render, SSO handler invariants/Authelia sync and app DNS reconciliation as
  the domain endpoint, and an imported `sso` value that the SSO handler rejects
  MUST fail and roll back that record. A failed save MUST be rolled back before
  the entry is reported `failed`, and the response MUST report `applied: false`
  with `partial: true` when only part of the plan was saved. *(config import
  tests: `unknown_top_level_and_record_fields_are_rejected`,
  `envelope_version_and_kind_are_strict`,
  `secret_shaped_app_values_are_rejected`,
  `secret_and_free_form_provider_fields_are_rejected`,
  `invalid_paths_datasets_pools_and_providers_are_rejected`,
  `dry_run_plan_is_pure_and_apply_is_idempotent`,
  `exported_ids_are_never_reused_for_new_records`,
  `domain_references_follow_the_server_generated_ddns_id`,
  `an_existing_domain_links_to_a_ddns_entry_created_by_the_import`,
  `ambiguous_existing_schedules_are_skipped`,
  `duplicate_storage_schedules_are_skipped_not_fatal`,
  `duplicate_buddy_schedules_are_skipped_not_fatal`,
  `duplicate_shares_are_skipped_not_fatal`,
  `duplicate_ddns_entries_are_skipped_not_fatal`,
  `duplicate_dataset_records_are_skipped_not_fatal`,
  `duplicate_apps_are_skipped_not_fatal`,
  `trimmed_domain_duplicates_are_skipped`,
  `imported_overlapping_snapshot_schedules_are_skipped`,
  `a_symlink_planted_after_the_plan_is_refused_at_apply`,
  `an_unreachable_agent_marks_the_plan_structural_only`,
  `legacy_afp_shares_are_skipped`,
  `a_provider_change_clears_the_old_credentials`,
  `the_buddy_store_and_parent_paths_are_refused`,
  `an_exported_document_round_trips_through_import`; contract tests:
  `config_import_requires_an_admin_and_defaults_to_dry_run`,
  `config_import_round_trips_an_export_through_the_http_routes`,
  `config_import_refuses_newer_schemas_unknown_fields_and_credentials`)*
- **FR-CFG-05** — The config export is **not** the installer recovery ZIP
  (FR-INSTALL-08). The recovery ZIP is bootstrap material (`talosconfig`,
  machine config, Talos secrets, `kubeconfig`, schematic/ISO facts) and is the
  only way to rebuild a lost control plane; it contains no application
  records. The config export is an owner-gated, versioned JSON document of
  declarative application records and contains no PKI, kubeconfig or Secret
  material, so it cannot recreate a node and explicitly reports
  `fullRestore: false` with the `backupGaps` an operator must back up
  out-of-band. Neither format supersedes the other.
- **FR-CFG-06** — Import is a declarative-record restore, not an app reinstall
  or a credential restore. Installing exported app records, restoring provider
  credentials, and automatically pushing the restored Samba/NFS configuration
  during import (the existing `/api/shares/apply` step remains manual) remain
  `[OPEN]`; the import report names the follow-up and the app section is
  reported skipped. Imported domains DO reconcile, however: the record is
  saved, then its Issuer/Certificate is rendered, the SSO handler invariants
  and Authelia sync run, and app DNS records are reconciled (FR-CFG-04).
- **FR-CFG-07** — API-owned node settings (D1) MUST be a versioned JSON
  document on the API state volume, written atomically (temp file + fsync +
  rename + parent-directory fsync) and migrated on load; an unreadable or
  newer-than-supported document MUST fail closed so it is never silently
  overwritten. A valid document that is rewritten by a migration MUST be copied
  aside first, and a version-less document that already has a `buddy` object is
  v1 shape, not a legacy flat document. The document MUST be seeded once when
  it does not exist (so a node that enabled Buddy receive through Helm keeps
  it), and those values MUST be ignored afterwards. On a web upgrade the seed
  MUST come from the current release's `helm get values` before `helm upgrade`
  (not from the post-upgrade pack render, whose override rebuild drops
  `buddy.*`); a fresh install seeds from chart-rendered `NASLOS_BUDDY_SEED_*`.
  `GET` and `PUT /api/system/settings` MUST be admin-only and audited. `GET
  /api/system/config/export` MUST include a `nodeSettings` section with only
  the declarative `receiveEnabled`/`receiveDataset` fields (no server paths or
  secrets); import MUST accept the section so an export round-trips but MUST
  NOT apply it because enabling receive needs live agent validation. *(tests:
  `node_settings::tests::a_legacy_document_is_migrated_backed_up_and_rewritten`,
  `node_settings::tests::a_versionless_current_shape_is_kept_and_backed_up`,
  `node_settings::tests::a_web_upgrade_seeds_a_helm_enabled_receive_before_the_new_values_apply`,
  `upgrade::ops::tests::a_web_upgrade_seeds_receive_from_the_current_release_not_the_new_pack`,
  `node_settings::tests::update_is_atomic_and_leaves_no_temp_files`,
  `node_settings::tests::concurrent_writers_keep_disk_and_memory_in_sync`,
  `node_settings::tests::a_newer_document_fails_closed_and_is_never_overwritten`,
  `server::config_export::tests::export_shape_uses_an_allow_list_and_deterministic_arrays`,
  `server::config_import::tests::an_exported_document_round_trips_through_import`)*
- **FR-CFG-08** — Scheduled disaster-recovery config backups MUST reuse the
  secret-free config export (FR-CFG-01..07), seal it and store it on a schedule
  with retention. The export MUST be sealed with the **cloud key hierarchy**
  exactly like a cloud backup chunk (a per-chain DEK that the node identity's
  KEK wraps, so the remote copy is never plaintext at rest) when pushed to an
  S3-compatible cloud destination, and MAY additionally be pushed to Buddy
  peers using the existing Buddy sealing and Ed25519 signing; the Buddy
  zero-knowledge guarantee (FR-BUD-02) MUST stay intact. The schedule and
  targets MUST live in the API-owned node settings (FR-CFG-07) under a new
  `dr` section (schema version 2, migrated from v1 on load) and MUST be
  written only through the admin-only, audited `PUT /api/system/settings`.
  Enabling the schedule MUST validate the cadence, the `keep` count (1..=100),
  at least one target and every named cloud destination **before** persisting
  anything or reading a Secret, so a rejected request changes nothing; a
  disabled section MUST save with no targets and MUST accept a destination that
  was deleted (surfaced as a warning, not a save blocker, so it can be cleared),
  but an **enabled** section MUST refuse a target or cloud destination that does
  not exist so a schedule cannot be saved where every run fails. A manual
  "Back up now" MUST run every target regardless of the schedule slot (a
  disabled schedule is a clear `409`), reporting the real per-target result so a
  failed run can be retried; runs MUST be serialized so a manual run while one
  is in flight is refused rather than racing the destination's sequence write.
  A manual run MUST be audited as manual and MUST NOT advance the
  scheduled-failure hysteresis. A scheduled run whose run-state write fails MUST
  back off rather than re-running every target on the next tick, and a failed
  run whose state cannot be recorded MUST still raise one alert (latching the
  alert state) so it is never silent. The run MUST retain `keep` copies per
  target by whole lineages, record the last run status and per-target outcome
  (with `nextRun` derived from the stored cadence so a schedule change during an
  in-flight run cannot restore the old slot), and audit every run. Only the
  health watcher raises the existing `backup_failure` alert event for scheduled
  failures, and only after a consecutive-failure hysteresis threshold, re-arming
  on the next success; the scheduler MUST NOT send a duplicate alert. A restore
  path
  MUST list the remote config backups, fetch and unseal one with the node
  identity/KEK, and feed it into the existing config import dry-run/apply flow
  (`POST /api/system/dr/restore`; apply requires `confirm: "apply"`). The
  declarative `dr` schedule/targets MUST be exported (FR-CFG-01) but the run
  status and the escrow checklist acknowledgements MUST NOT be. *(tests:
  `dr::tests::sealing_round_trip_recovers_the_export_bytes`,
  `dr::tests::the_stored_chunks_are_not_the_plaintext`,
  `dr::tests::unsealing_with_a_different_identity_fails`,
  `dr::tests::targets_are_canonical_and_validated`,
  `dr::tests::empty_targets_are_rejected`,
  `dr::tests::is_due_only_fires_once_per_slot`,
  `dr::tests::schedule_due_computation_is_strictly_in_the_future`,
  `node_settings::tests::a_v1_document_migrates_to_v2_with_an_empty_dr_section`,
  `node_settings::tests::dr_writes_persist_and_do_not_touch_the_buddy_generation`,
  `node_settings::tests::updating_the_dr_schedule_merges_fields_and_recomputes_next_run`,
  `dr::tests::a_cloud_push_publishes_lists_fetches_unseals_and_imports`,
  `dr::tests::a_second_cloud_push_is_a_new_sequence_and_both_list`,
  `dr::tests::a_disabled_section_accepts_no_targets_and_a_dangling_destination`,
  `dr::tests::a_failed_record_backs_off_and_a_success_clears_it`,
  `dr::tests::a_changed_schedule_is_due_again_immediately`,
  `dr::tests::the_restore_client_uses_the_shared_sequence_dir_so_withholding_is_caught`,
  `dr::tests::only_one_run_may_hold_the_lock`,
  `dr::tests::an_unrecordable_failure_alerts_once`,
  `node_settings::tests::manual_runs_are_marked_and_a_later_scheduled_run_clears_the_flag`,
  `node_settings::tests::a_run_completion_cannot_restore_an_old_cadences_slot`,
  `health_watch::tests::a_manual_failure_does_not_count_as_a_scheduled_failure`,
  `health_watch::tests::a_manual_run_is_neutral_to_the_scheduled_hysteresis`,
  `alert_policy::tests::config_backup_alerts_only_after_the_threshold_and_rearms_on_success`,
  `node_settings::tests::the_dr_export_omits_runtime_state_and_acknowledgements`,
  `server::config_export::tests::export_shape_uses_an_allow_list_and_deterministic_arrays`,
  `server::tests::dr_settings_and_routes_are_admin_only`)*
### 3.16 RBAC roles (`FR-RBAC`)

Naslos adds three privileged roles on top of the authenticated baseline:
**read-only** (`naslos_readonly`), **operator** (`naslos_operators`) and
**admin** (`naslos_admins`). The full role matrix, route classification and
migration plan are in [`docs/rbac-audit.md`](rbac-audit.md). Roles, the
single `require_role` middleware and the per-route table are implemented in
`rust/api/src/rbac.rs`. Phase 2 is behavior-preserving: every existing owner
route is classified **admin** (`naslos_admins` keeps its full surface and
`naslos_users` still gets `403`), while route delegation to operator/read-only
is Phase 4. The Authelia admission change (FR-RBAC-09) and MCP scope-to-role
parity (FR-RBAC-07) remain open.

- **FR-RBAC-01** — Roles MUST be ordered read-only < operator < admin, and a
  higher role MUST be a superset of the lower ones. `naslos_users` MUST remain
  the authenticated baseline (dashboard, metrics and own identity only), not a
  privileged role; `naslos_admins` MUST remain the highest role.
  **[IMPLEMENTED]** *(tests: `role_precedence_is_admin_operator_readonly`,
  `naslos_users_stays_baseline`)*
- **FR-RBAC-02** — The role MUST be derived per request from the trusted
  `Remote-Groups` header injected through the SEC-3/SEC-10 proxy gate, matched
  case-insensitively. `naslos_admins` MUST map to admin, else
  `naslos_operators` to operator, else `naslos_readonly` to read-only, else
  the authenticated baseline; other groups MUST NOT grant a role. No email,
  display name, path, query, body or client-supplied header may grant a role.
  **[IMPLEMENTED]** *(test:
  `role_mapping_ignores_untrusted_identity_sources`)*
- **FR-RBAC-03** — Authorization MUST be enforced in one middleware that runs
  after `require_auth`; handlers MUST NOT perform ad-hoc role checks. A
  missing identity MUST remain `401`, and an authenticated user with an
  insufficient role MUST receive the existing `403` JSON string body
  `"Forbidden"`. The SEC-10 proxy-secret gate MUST NOT be weakened or bypassed.
  **[IMPLEMENTED]** *(tests: `every_route_declares_a_minimum_role`,
  `forged_identity_cannot_bypass_the_public_auth_layers`,
  `operator_and_readonly_groups_are_denied_on_owner_routes`)*
- **FR-RBAC-04** — Every `(method, path)` pair on the owner surface MUST
  declare a minimum role, and an unclassified route or method MUST fall into
  the admin bucket (deny-by-default). Safe methods MUST never exceed
  read-only on a route the read-only role may use, and an unsafe method MUST
  be assigned operator or admin unless a documented non-mutating exception
  exists. The `/api/{*rest}` fallback MUST stay behind authentication.
  **[IMPLEMENTED]** *(tests: `unclassified_route_falls_into_the_admin_bucket`,
  `every_route_declares_a_minimum_role`,
  `user_routes_are_baseline_and_owner_routes_are_admin`)*
- **FR-RBAC-05** — The owner-only surfaces MUST require admin and MUST NOT be
  delegated to operator or read-only: users/groups/passwords and identity
  writes; MCP settings and tokens; DDNS entries and credentials; domains,
  certificates and SSO; chart sources, app exposure/auth changes, privileged
  installs, app uninstall and VM delete; host network changes, system
  upgrade/reboot;
  pool destroy, device changes and dataset destroy; Buddy peer
  authorization/identity/restore; audit read/verify/export; config
  export/import; encryption key custody; external directory/Kerberos
  configuration; terminal exec. **[IMPLEMENTED — phase 2]** All of these stay
  in the admin bucket; the operator/read-only denials are tested by
  `operator_and_readonly_groups_are_denied_on_owner_routes`.*
- **FR-RBAC-06** — Read-only MUST be limited to non-secret inventory/status
  reads and MUST NOT mutate anything. Operator MUST be limited to
  workload-scoped, reversible or confirmed day-2 operations (VM
  create/update/start/stop/restart/snapshot/restore, shares, dataset
  create/snapshot, app install/update, schedules,
  replication run/cancel, ACL presets, alert tests) and MUST NOT reach
  platform-destructive, identity, credential or security-configuration
  surfaces. The implementation's per-route table is authoritative; this
  requirement's matrix is in `docs/rbac-audit.md` §3.2/§4.
  **[IMPLEMENTED — phase 2]** No route is delegated yet, so both roles are
  confined to the baseline routes; the per-route delegations are Phase 4.*
- **FR-RBAC-07** — MCP MUST remain a separate bearer-token surface and MUST
  NOT become a role escalation path: `read`, `write` and `full` stay
  authoritative (FR-MCP-03/04), `tools/list` filtering is not enforcement,
  and `tools/call` MUST re-check the token scope against the route's minimum
  role before dispatch. The synthetic MCP identity MUST carry the scope's
  effective role (`read` → read-only, `write` → operator, `full` → admin),
  and the internal router MUST stay unreachable from the HTTP listener.
  **[IMPLEMENTED — scope level + synthetic role] [OPEN — phase 4]** Token
  scopes and `confirm` stay authoritative and every call is durably audited;
  identity/credential/egress tools are `full`, so a `write` token cannot
  reach them even before routes are delegated. Existing regression test:
  `internal_router_answers_with_a_synthetic_identity_and_hides_public_routes`.*
- **FR-RBAC-08** — Migration MUST be behavior-preserving for existing admins:
  `naslos_admins` keeps full access without joining a new group, every
  current owner route stays in the admin bucket until deliberately
  reclassified, the `401`/`403` split and JSON error shape stay unchanged,
  and `/api/auth/me` only gains fields. A user in no privileged group MUST
  continue to receive `403` on owner routes. The role rollout MUST proceed in
  the phases in `docs/rbac-audit.md` §6.1. **[IMPLEMENTED]** *(tests:
  `every_owner_route_is_403_for_non_admins`,
  `admin_requests_are_not_blocked_by_the_auth_layers`,
  `operator_and_readonly_groups_are_denied_on_owner_routes`)*
- **FR-RBAC-09** — Authelia MUST admit `naslos_operators` and
  `naslos_readonly` in its LDAP `users_filter` before those groups can log
  in, and operator MUST be subject to the same two-factor rule as admin.
  Read-only MAY remain one-factor. These auth changes MUST be made in a
  dedicated reviewed change with a live login drill, not as a side effect of
  route classification. **[OPEN — auth change]** The API already derives the
  new groups; Authelia still admits only `naslos_users`/`naslos_admins`, so a
  user in only a new group cannot log in yet. Planned live drill:
  admin/operator/read-only/baseline login matrix.*
- **FR-RBAC-10** — The route inventory MUST be testable: a contract test MUST
  walk every registered `(method, path)` and fail when a route has no minimum
  role, a moved route loses its expected role, or the role hierarchy is not
  monotonic. **[IMPLEMENTED]** *(tests: `every_route_declares_a_minimum_role`,
  `role_hierarchy_is_monotonic`)*

### 3.17 Audit log (`FR-AUD`)

Naslos records every mutating action in an append-only, tamper-evident audit
log on the state volume. The record shape, storage layout, retention and
failure semantics are specified in [`docs/rbac-audit.md`](rbac-audit.md) §7
and implemented in `rust/api/src/audit.rs`. HTTP mutations (including denied
requests), MCP `tools/call` and audit reads are covered. Terminal/VNC session
records, Buddy peer mutations and background/system actors are the remaining
coverage in FR-AUD-03/10 and are marked `[OPEN]` below.

- **FR-AUD-01** — The audit log MUST be append-only JSON Lines stored under
  `/var/lib/naslos/audit/` on the state volume, with directory mode `0700`,
  file mode `0600`, `O_APPEND` writes and an `fsync` before the mutation
  proceeds. There MUST be no update, delete or purge API/UI.
  **[IMPLEMENTED]** *(test: `survives_restart_and_appends`)*
- **FR-AUD-02** — Every record MUST carry the stable fields `v`, `seq`, `id`,
  `ts`, `requestId`, `prev`, `hash`, `actor`, `source`, `action`, `outcome`
  and `correlation` as specified in `docs/rbac-audit.md` §7.2. `begin` and
  `end` records MUST share a correlation id, and the JSON MUST be canonical
  enough for deterministic hashing. **[IMPLEMENTED]** *(tests:
  `record_shape_and_chain`, `request_ids_are_validated`)*
- **FR-AUD-03** — The audit log MUST cover every unsafe `/api` request that
  reaches a handler (including 4xx/5xx outcomes and authorization denials
  with a known actor, plus role-denied safe methods), every MCP `tools/call`,
  terminal session open/close, Buddy peer mutations, and background mutations
  (snapshots, scrub, SMART, replication/cloud sync, DDNS, certificates,
  Buddy schedules, network watchdog, upgrades). Ordinary safe reads, health
  probes and unauthenticated `401`s MUST NOT flood the durable log. A
  WebSocket upgrade MUST be refused with `503` while the log is degraded.
  **[IMPLEMENTED — HTTP/MCP/terminal] [OPEN — VNC (WP-03), Buddy peer
  mutations (WP-06), background/system jobs]** *(tests:
  `denied_mutations_are_audited_with_the_actor`,
  `audit_records_a_mutation_and_refuses_after_degrade`,
  `mcp_read_calls_are_audited_without_arguments`)*
- **FR-AUD-04** — Each record MUST identify the actor (user, MCP token,
  system component or peer key fingerprint), the source (method, route
  template, peer address, optional trusted client address and truncated user
  agent), the UTC RFC 3339 nanosecond timestamp and the outcome. A valid
  client `X-Request-ID` MUST be accepted and echoed, otherwise one MUST be
  generated; async work MUST correlate by job/operation id. Client addresses
  MUST only be recorded when the proxy sets them and the API trusts that
  header. **[IMPLEMENTED]** *(tests: `request_ids_are_validated`,
  `request_ids_are_echoed_and_audit_redacts_the_request_surface`,
  `request_id_is_echoed_on_public_and_unauthenticated_responses`)*
- **FR-AUD-05** — The audit log MUST NOT contain request/response bodies, MCP
  arguments, query strings, cookies, authorization headers, passwords, NT
  hashes, TOTP/WebAuthn secrets, proxy secrets, MCP tokens or their hashes,
  Buddy KEKs/DEKs or private keys, TLS private keys, DDNS/cloud/SMTP/webhook
  credentials, dataset encryption keys/passphrases or config-export contents.
  A recursive redactor MUST replace forbidden keys in any allow-listed params,
  and `action.target` MUST never be a secret. **[IMPLEMENTED]** *(tests:
  `redacts_canary_secrets_in_params`,
  `request_ids_are_echoed_and_audit_redacts_the_request_surface`,
  `mcp_read_calls_are_audited_without_arguments`)*
- **FR-AUD-06** — Records MUST be tamper-evident via a SHA-256 hash chain
  (`hash` over the canonical record and `prev` as the previous hash) with a
  checkpoint that anchors the prospective tail before each record and records
  pruned-segment head hashes. Startup and an admin-only verify endpoint MUST
  detect edited, reordered, deleted, inserted or truncated records. A keyed
  MAC or off-box checkpoint SHOULD be added because a plain hash chain cannot
  stop a writer with full volume access. Verification failure MUST NOT
  auto-repair or truncate the log; an on-demand verify that fails MUST mark
  the log degraded and raise one alert **before** returning, so mutations
  are refused from then on. **[IMPLEMENTED]** The plain hash chain remains
  the baseline; a keyed MAC/off-box checkpoint is still a SHOULD. *(tests:
  `chain_detects_edited_and_deleted_records`,
  `truncating_the_active_tail_fails_verification`,
  `a_missing_checkpoint_fails_verification`,
  `tampering_after_startup_degrades_and_refuses_mutations`)*
- **FR-AUD-07** — Retention MUST be bounded by age and bytes (proposed
  defaults 90 days / 16 MiB, 8 MiB segments, below the shared state
  volume). Pruning MUST remove only the oldest sealed segments, MUST never remove the active segment or the newest
  sealed segment, and MUST write an `audit.retention.prune` record with the
  pruned segment hashes. A full volume MUST fail closed rather than silently
  truncate or drop records. **[IMPLEMENTED]** *(test:
  `retention_prunes_only_sealed_segments_and_records_it`)*
- **FR-AUD-08** — Audit failure semantics MUST be fail-closed: a begin record
  MUST be durably written before the handler runs; if that write fails, the
  mutation MUST be refused with `503` and the handler MUST NOT run. An
  end-record failure MUST mark the subsystem degraded, alert, refuse all
  subsequent mutations and return an explicit error that the action may have
  applied; it MUST NOT return a success response with an unaudited outcome.
  While degraded, reads MAY proceed and `/api/ready` MUST report the audit
  state. Durable appends (fsync included) MUST run on the Tokio blocking pool,
  never on an async worker, and no `std::sync::Mutex` may be held across an
  `.await`. A missing/unwritable audit directory at startup MUST be a fatal
  configuration error for the API. **[IMPLEMENTED]** *(tests:
  `degraded_log_refuses_begin`, `audit_begin_failure_refuses_the_mutation_without_a_record`,
  `audit_end_failure_degrades_and_reports_may_have_applied`,
  `audit_records_a_mutation_and_refuses_after_degrade`,
  `mcp_mutations_fail_closed_when_audit_is_degraded`,
  `durable_appends_do_not_block_the_async_runtime`)*
- **FR-AUD-09** — Audit access MUST be admin-only and owner-gated: a bounded
  query, chain verification and JSONL export MAY be exposed at
  `/api/audit`, `/api/audit/verify` and `/api/audit/export`; there MUST be no
  mutation, purge or delete route. The audit viewer/export MUST itself be
  audited. **[IMPLEMENTED]** *(tests:
  `audit_routes_are_admin_only_and_the_read_is_audited`,
  `the_export_limit_honours_the_documented_maximum`,
  `export_returns_more_than_the_query_limit`)*
- **FR-AUD-10** — MCP MUST record every `tools/call` durably (token id/name,
  tool, scope, status, duration, generated MCP call id) while NEVER recording
  arguments; the existing in-memory ring MAY remain as a UI convenience.
  System actors MUST be recorded for scheduled/background work, and Buddy
  peer mutations MUST record the peer key fingerprint rather than a
  username. **[IMPLEMENTED — MCP and Buddy receiver enroll/chunk/manifest/
  prune] [OPEN — system actors]** *(tests:
  `mcp_read_calls_are_audited_without_arguments`,
  `refused_mcp_calls_are_audited_without_arguments`,
  `mcp_mutations_fail_closed_when_audit_is_degraded`; receiver mutations
  refuse with 503 while the audit log is degraded)*

- **FR-BUD-25** — A configured Buddy receive dataset that overlaps a share or
  a registered app dataset MUST be refused with a visible reason, not a silent
  `503`: `GET /api/system/settings` MUST carry `buddy.receiveRefusedReason` and
  `GET /api/buddy/status` MUST name the same reason while it is refused. The
  UI MUST show a warning and prompt for another dataset. The settings read MUST
  NOT mutate anything and MUST stay silent when the share/registry stores did
  not load (never a false all-clear). *(tests:
  `the_seeded_share_backed_path_reports_the_refusal_reason`,
  `a_path_outside_every_share_is_not_refused`,
  `settings_surface_a_refused_buddy_receive_reason`,
  `a_combined_body_with_a_bad_ups_section_does_not_apply_buddy`)*

### 3.18 UPS power management (`FR-UPS`)

D2: a **network** NUT client only. The API talks to an existing `upsd` over
TCP 3493; there is no USB handling and no new privileged pod. See
[ups.md](ups.md).

- **FR-UPS-01** — The UPS target MUST be API-owned node settings (D1), not Helm
  installer keys: `GET|PUT /api/system/settings` carries a `ups` section with
  `enabled`, `host`, `port` (default 3493), `upsName`, the shutdown policy and
  the graceful VM-stop timeout. A rejected `PUT` MUST change nothing: every
  supplied section is validated before any is applied (including a combined
  Buddy+UPS body) and before the credential Secret is written. Settings MUST be
  admin-only and audited, MUST
  survive a web upgrade (they live in the API-owned store, not chart values),
  and MUST be included in the config export **without any credential**.
  Credentials MUST be stored only in the `naslos-ups-credentials` Kubernetes
  Secret, MUST never appear in the settings JSON or the export, and the
  export's `backupGaps` MUST name them. A schema bump that adds the section
  MUST migrate an older document on load (UPS disabled by default) and back the
  original up first. *(`node_settings` tests
  `a_v1_document_migrates_to_v2_with_a_disabled_ups_section`,
  `a_v2_document_round_trips_the_ups_section`,
  `the_ups_export_carries_no_credential_signal`; route test
  `ups_settings_round_trip_and_the_test_endpoint_needs_a_target`)*
- **FR-UPS-02** — The API MUST poll the NUT server with a minimal, bounded NUT
  TCP client (`LIST VAR`, `LOGIN` only when credentials are set), parse the
  `VAR` lines, and expose a `POST /api/system/ups/test` probe and a
  secret-free live status for the dashboard card. The client MUST cap the
  response size and total exchange time, MUST require a completed
  `END LIST VAR` (a truncated response is an error, never a reading), and MUST
  treat a malformed `battery.charge` (NaN, negative, non-numeric) as unknown,
  never 0%. Polls are keyed to the UPS section only: an unrelated node-settings
  write MUST NOT reset a live machine. *(tests:
  `parses_var_lines_and_quoted_values`,
  `parses_a_whole_list_var_body`,
  `status_tokens_are_parsed_independently_of_order`,
  `a_truncated_list_var_is_an_error_not_a_reading`,
  `a_complete_list_var_is_a_reading`,
  `a_malformed_charge_reads_as_unknown_not_zero`,
  `an_unrelated_settings_save_does_not_reset_a_shutdown`)*
- **FR-UPS-03** — On-battery, low-battery and comms-lost alerts MUST be raised
  through every enabled channel with transition hysteresis: one alert per
  outage, re-armed only after utility power returns. *(tests:
  `battery_percent_threshold_triggers_once_and_alerts_with_hysteresis`,
  `a_cancel_clears_the_outage_latches_so_a_new_outage_alerts_again`,
  `comms_lost_alerts_once_per_outage`)*
- **FR-UPS-04** — When the configured shutdown policy (a battery-percent floor
  OR a continuous on-battery duration) is reached, the API MUST run a bounded
  sequence — gracefully stop VMs through vmd, force-stop any survivor after the
  graceful window, scale app workloads down, flush host writes, then power the
  node off through Talos — and MUST NEVER run `zpool export`. The sequence MUST
  be a testable state machine with an injectable clock. Utility power returning
  before the node has powered off MUST cancel it, at any stage before `Done`,
  and restore exactly what it changed: the VMs it stopped and the app workloads
  it scaled (to their recorded prior replica counts, and only when the
  scale-down ran). That restore record MUST be persisted (`UPS_SHUTDOWN_RECORD`,
  default `/var/lib/naslos/ups-shutdown.json`) so a restart mid-outage can still
  cancel and restore precisely those workloads. Only a positive `OL` (with no
  `OB`) counts as power restored. An admin MUST be able to abort a live sequence (`POST
  /api/system/ups/cancel`, admin + audited) and disabling the client MUST abort
  it too, so no path leaves a frozen half-shutdown. Every abort reason (admin
  cancel, client disable, power restored) MUST share one abort/restore path that
  queues the VM restarts and app restore and emits the reason-specific notice;
  a partial restore MUST persist only the failed workloads (atomically) and
  delete the record when nothing remains. Disarming the policy depends on the
  reason: a **manual cancel or client disable** MUST leave the policy disarmed
  until the UPS reports a positive `OL` again (a policy change while still on
  battery MUST NOT re-arm it, so a cancel is not undone on the next poll while
  the battery is still below the threshold), while a **power-return abort**
  leaves the policy armed because the `OL` reading that caused it is itself the
  re-arm, so a renewed outage still shuts the node down. A cancel that restores
  a persisted record from a previous process follows the same rule for its
  reason, and the record MUST be deleted only after the restore succeeds.
  Ordinary outage recovery
  (no shutdown triggered) MUST NOT claim a cancellation. A failed Talos
  power-off MUST be retried with backoff and alerted, not latched. *(tests:
  `seconds_on_battery_trigger_uses_elapsed_time`,
  `power_return_requests_a_cancel_before_the_shutdown_point`,
  `bounded_graceful_stop_then_force_then_shutdown`,
  `all_vms_stopping_early_skips_the_force_stop`,
  `a_cancel_after_the_app_scale_down_restores_the_apps`,
  `a_talos_stage_cancel_is_still_possible`,
  `a_manual_cancel_suppresses_the_trigger_until_power_returns`,
  `a_policy_change_while_on_battery_keeps_the_suppression`,
  `a_cancel_during_graceful_vms_still_restores_a_persisted_record`,
  `a_power_return_with_a_persisted_record_restores_and_clears_after`,
  `every_abort_reason_routes_through_one_restore_path`,
  `a_partial_restore_persists_only_the_failed_workloads`,
  `shutting_down_clears_in_the_same_tick_as_a_successful_restore`,
  `a_momentary_restore_does_not_disable_future_shutdowns`,
  `shutting_down_stays_visible_after_a_tick_with_a_persisted_record`,
  `a_merge_never_overwrites_a_recorded_prior_count_with_zero`,
  `an_explicit_abort_reports_whether_scale_down_ran`,
  `an_ambiguous_status_does_not_cancel_a_shutdown`,
  `a_failed_talos_power_off_retries_and_stays_cancellable`,
  `the_cancel_route_refuses_when_no_shutdown_is_active`)*
- **FR-UPS-05** — Network egress to the NUT host MUST be explicit: the chart
  value `networkPolicy.upsCIDR` (default empty = no egress) MUST render an API
  egress NetworkPolicy on TCP 3493. It is operator chart config, not an
  installer key, so a web upgrade that re-renders values without the operator's
  profile resets it; this limitation MUST be documented. *(test: `helm template`
  render with `networkPolicy.upsCIDR` set; `helm lint` on both overlays)*

### 3.19 Easy mode and first-run setup (`FR-EASY`)

D10: one UI with a per-user Easy/Advanced toggle. Easy mode only hides and
composes UI; the API and RBAC are unchanged. D11: the wizard is triggered by
seeded state. E1 owns the setup state, its endpoints, the shell redirect and the
per-user preference; the wizard UI (E3, FR-EASY-10…15), folders (E4) and Easy
Home/Apps (E5) compose those APIs without changing them.

- **FR-EASY-01** — First-run setup state MUST live in the API-owned node
  settings (`setup` section of `node-settings.json`, schema v7; v5 added the
  setup section, v6 added NetBird remote access and v7 added the `server`
  section): `completed`,
  `completedAt` (JSON string or `null`, always serialized), `steps{}` mapping
  step names to `done` or `skipped`, and `defaultMode` (`easy` or `advanced`).
  On load, a document with no setup record is seeded once from storage
  presence: a missing/unreadable pools mount root MUST fail safe to
  `completed=true`, `completedAt` recorded and `defaultMode=advanced`; a
  readable root (empty or containing a directory) MUST leave the seed pending
  until the agent's `list_pools()` answers authoritatively. A non-empty agent
  listing seeds `completed=true`, `completedAt` and `defaultMode=advanced` (so
  an upgraded node never sees the wizard, and a stray host directory does not
  suppress a fresh node's wizard); an empty listing seeds `completed=false`,
  `completedAt=null` and `defaultMode=easy`; an unreachable or unconfigured
  agent MUST leave the seed pending and reads MUST answer the fail-safe
  completed Advanced state, never persisting `completed=false`. While pending,
  `GET /api/setup/state` MUST return that fail-safe state. An existing setup
  record MUST be preserved as written (a late agent answer is a no-op), a
  migrated document MUST be backed up before the rewrite, and writes MUST be
  atomic. The web-upgrade seed MUST leave `setup` absent so the new API
  performs this seed. *(tests:
  `migration_waits_for_the_agent_and_persists_advanced_when_a_pool_exists`,
  `migration_waits_for_the_agent_and_seeds_fresh_easy_when_no_pool_exists`,
  `a_stray_directory_in_the_pools_root_does_not_suppress_the_fresh_seed`,
  `a_missing_or_unreadable_pools_root_seeds_completed_advanced_fail_safe`,
  `an_existing_setup_record_is_preserved_by_migration`,
  `a_web_upgrade_seed_without_setup_is_seeded_by_the_agent`,
  `an_unavailable_agent_leaves_the_seed_pending_and_fail_safe`)*
- **FR-EASY-02** — `GET /api/setup/state` MUST be readable by every
  authenticated user (the shell needs it to redirect an admin and explain setup
  to non-admins); it MUST answer `500` when node settings failed to load.
  `PUT /api/setup/steps/{step}` (`{"status":"done"|"skipped"}`),
  `POST /api/setup/complete` and `POST /api/setup/rerun` MUST be admin-only and
  audited by the normal middleware. A step name MUST be trimmed and
  ASCII-lowercased before validation (so `Storage` is stored as `storage`), and
  the normalised value MUST be a bounded lowercase slug (1–64 letters, digits,
  `-` or `_`); anything else MUST be refused with `400`. Complete sets
  `completedAt` idempotently;
  rerun resets `completed`, `completedAt` and `steps` while keeping
  `defaultMode`. `GET /api/system/settings` MUST expose the `setup` section, the
  config export MUST include it (it carries no secrets), and the config import
  MUST accept it and report a skip when it differs (setup is API-owned, never
  applied by import). *(tests:
  `setup_state_is_readable_by_users_and_written_only_by_admins`,
  `setup_and_preference_routes_have_the_documented_roles_and_actions`,
  `rerun_setup_keeps_an_advanced_default_mode`,
  `export_shape_uses_an_allow_list_and_deterministic_arrays`,
  `node_settings_skip_report_tracks_guard_changes_and_is_labelled`)*
- **FR-EASY-03** — The per-user Easy/Advanced preference MUST be stored
  server-side keyed by the caller's normalized uid, so it follows the user
  across browsers (versioned JSON, `ACCOUNT_PREFERENCES_PATH`, default
  `/var/lib/naslos/account-preferences.json`, atomic write; reads fall back when
  the file is corrupt/newer while writes fail closed). `GET` and
  `PUT /api/account/preferences` MUST be baseline (`naslos_users`) routes; the
  uid MUST come only from the trusted `Remote-User` header (a body `uid` is
  rejected) and a caller MUST only read or write their own preference. The PUT
  body MUST be an object with a required `mode` field. A string `mode` MUST be
  trimmed and ASCII-lowercased before validation (so `"EASY"` and `" default "`
  are accepted as `easy` and `default`); the normalised value MUST be one of
  `{"mode":"easy"|"advanced"|"default"|null}`. `"default"` and `null` clear it,
  while anything else — a missing `mode`, empty/invalid or non-string/non-null
  value, or body `uid` — is a `400`. The response carries
  `{mode, defaultMode, explicit}`. Both handlers MUST require the node-settings
  store to have loaded (a corrupt/newer document answers `500`, never inventing
  an Easy default). An unset or cleared preference MUST fall back to
  `setup.defaultMode`. Every PUT MUST be audited as
  `account.preferences.update`. *(tests:
  `a_preference_round_trips_and_falls_back_when_cleared`,
  `a_corrupt_or_newer_file_fails_closed_for_writes_but_reads_default`,
  `account_preferences_are_scoped_to_the_caller_and_fall_back_to_the_default`,
  `preferences_fail_closed_when_node_settings_did_not_load`,
  `setup_and_preference_routes_have_the_documented_roles_and_actions`)*
- **FR-EASY-04** — The UI shell MUST redirect an admin to `/setup` while
  `setup.completed=false`, and MUST show a non-admin the "Setup in progress"
  page instead of any route content (never redirecting them into the wizard);
  an unreadable `/api/auth/me` MUST NOT be treated as non-admin (neither gate
  applies until identity is read). The shell MUST re-fetch setup state on
  focus/visibility and poll while incomplete, so the admin redirect and the
  non-admin progress page both recover without a reload. The `/setup` wizard
  MUST offer **Skip setup**, which marks setup complete and returns
  to the dashboard; Settings MUST offer **Run setup again** (admin-only, hidden
  from non-admins) and route back to `/setup`. For administrators, Easy
  navigation MUST contain Home, Folders, Apps, Remote access
  (`/remote-access`), Backup, Users and Settings; Advanced MUST keep the
  grouped sidebar with Remote access in Networking. For non-admins, the
  sidebar MUST show only Dashboard, Files, Search and Account (FR-FILE-15;
  mocked tests in `ui/tests/files.spec.ts`); this supersedes the list above
  for non-admins in both modes. A visible Easy/Advanced toggle
  MUST sit in the sidebar footer, be gated on the loaded shell state (no
  pressed button before the preference resolves), use no colour transition
  that can drop contrast mid-switch, and persist through
  `PUT /api/account/preferences`. Easy mode MUST only hide and compose UI: the
  API and RBAC stay unchanged. The shell and setup page MUST be axe-clean in
  both themes. *(tests: `ui/tests/setup.spec.ts`,
  `ui/tests/a11y.spec.ts` Easy/Advanced shell and setup-page scans)*
- **FR-EASY-05** — `POST /api/folders` MUST compose one folder in order:
  (1) create the ZFS dataset `<pool>/<name>`, (1b) provision that dataset root
  to the share service identity (`10001:10000`, mode `02770`, or inherited
  ownership when the agent cannot chown, rejecting symlinks and paths outside
  `/var/mnt`) through the agent (`POST /api/v1/shares/dataset-owner`, matching
  `set_share_owner`), (2) create an enabled, browseable SMB share rooted at
  that dataset's mountpoint (with the optional `timeMachine` flag), (3) apply
  a permission preset through the existing ACL preset API and its allow-list /
  service-account guards, and (4) when `keepVersions=true`, create an enabled
  daily snapshot schedule on the dataset at `02:00` keeping the newest 7
  snapshots by default (an optional `keep` between 1 and 365). The body is
  `{name, pool, preset, timeMachine?, keepVersions?, keep?}`; `name` must
  satisfy both the share-name and dataset component rules and `preset` must be
  an existing allow-listed preset (unknown presets are `400`). Easy mode
  presents the presets `private`, `group-read` and `group-write` as **Only
  me**, **Household can read** and **Household can read and write**, where
  "household" is the standard users group the ACL editor resolves; no new
  preset is invented. Preflight MUST reject a missing pool (`404`), either
  store (`shares` or `samba_users`) failing to load (`503`), the VM-reserved
  folder name `vms` (`<pool>/vms`; `409`), an existing target dataset or share
  name (`409`), or any share path overlapping the new path in either direction
  (ancestor, descendant or equal; `paths_overlap`, `409`) BEFORE any mutation.
  The whole sequence MUST hold one per-folder lock shared with delete, and
  dataset create → GUID capture → mountpoint verification → ownership
  provisioning (through the dataset-create core that takes the already-held
  `lock_dataset(full)` guard) MUST stay under the same dataset lock; the
  created dataset mountpoint MUST equal the expected share path before owner
  provisioning, and the lock stays held through share creation. The created
  dataset's GUID and the created share's full identity MUST be captured
  immediately; rollback MUST roll back every resource this request created in
  reverse order (schedule, share, dataset — the ACL has no standalone resource
  and is removed with the newly created dataset) and MUST NEVER destroy or
  modify a pre-existing dataset, share, schedule or ACL. The share rollback MUST use an APPLY_LOCK-held delete-if-unchanged
  helper (refusing to touch a replaced or modified share), and if that share
  rollback fails the dataset rollback MUST be aborted. The dataset rollback is
  non-recursive and MUST destroy ONLY when the current dataset's GUID equals
  the captured GUID (via the expected-GUID destroy helper), so a replacement
  created under the same name is untouched. A failed rollback MUST be reported
  explicitly in the response with a `leftBehind` array of `{kind, name, error}`
  entries and an error message naming what was left behind, and MUST write an
  audit event `folders.rollback.failed` with `failedStep`, `cause`,
  `rolledBack` and `leftBehind`. A successful create MUST return a non-null
  `folder` built from the created dataset/share/schedule (never from a
  re-list); if the created schedule's id cannot be determined, the request
  MUST delete the schedule it created for that target and report the outcome
  (`rolledBack` if removed, `leftBehind` if refused). The route is admin-only
  and audited as `folders.create` by the normal middleware. *(tests:
  `rust/api/tests/folders.rs`
  `create_folder_composes_resources_audits_and_deletes`,
  `create_provisions_fresh_root_for_share_identity_before_acl`,
  `create_owner_step_failure_rolls_back_dataset`,
  `create_folder_with_time_machine_and_no_versions`,
  `create_success_never_returns_null_folder_when_relist_fails`,
  `rollback_when_share_step_fails_leaves_nothing_behind`,
  `rollback_when_acl_step_fails_removes_share_and_dataset`,
  `rollback_when_schedule_step_fails_restores_share_and_dataset_only`,
  `failed_rollback_reports_left_behind_and_audits`,
  `failed_rollback_when_dataset_is_replaced_leaves_replacement_untouched`,
  `failed_rollback_when_share_is_replaced_leaves_replacement_and_dataset`,
  `create_preflight_rejects_existing_dataset_share_and_bad_preset`,
  `create_preflight_rejects_overlapping_ancestor_and_descendant_shares`,
  `create_preflight_rejects_unloaded_samba_users_store`,
  `create_rejects_vm_reserved_vms_name_before_any_mutation`,
  `create_rejects_a_mountpoint_mismatch_before_provisioning`,
  `dataset_swap_between_create_and_capture_is_blocked_by_dataset_lock`,
  `schedule_steps_validate_keep_bounds`; unit tests
  `unknown_created_schedule_cleanup_removes_only_new_target_schedules`,
  `restore_schedules_checked_reports_a_refused_restore`,
  `delete_share_if_unchanged_reports_a_missing_share_as_missing`,
  `delete_share_if_unchanged_reports_a_replaced_share`)*
- **FR-EASY-06** — `GET /api/folders` MUST classify a dataset as a folder when
  its cleaned mountpoint is served by at least one **enabled, browseable SMB**
  share (`protocol == Smb && enabled && browseable`) rooted exactly at that
  mountpoint; NFS, disabled and non-browseable shares do not classify it. One
  folder is returned per dataset, choosing the matching share by plain name
  order (`a.name.cmp(&b.name)`), and every other dataset MUST be returned in
  an `advanced` array (a share rooted in a subfolder, an ancestor share on a
  parent dataset, or a share on a descendant path does not classify the
  dataset as a folder). The response MUST be `{folders: [{name (share name),
  dataset, pool, path, used, avail, share, timeMachine, keepVersions,
  schedule}], advanced: [Dataset]}` with arrays never `null`. A folder's
  `schedule` is its enabled exact-target snapshot schedule (if any; disabled
  schedules do not count and an enabled match is preferred when several exist)
  and `keepVersions` is `true` when such an enabled schedule exists. The route
  MUST be admin-only like `GET /api/shares` and `GET /api/datasets`, MUST answer
  `503` when the share store did not load (never misclassify shares as
  advanced), and maps agent failures through the normal agent error shape.
  *(tests: `list_classifies_folders_and_advanced_items`,
  `classification_requires_exact_enabled_browseable_smb_share`,
  `disabled_schedule_is_not_keep_versions`,
  `create_folder_composes_resources_audits_and_deletes`)*
- **FR-EASY-07** — `DELETE /api/folders/{name}?confirm=<folder name>` MUST
  require `confirm` to equal the folder (share) name exactly before any
  mutation (`400` otherwise), MUST be admin-only and audited as
  `folders.delete` with target `name`, and MUST only act on an enabled,
  browseable SMB share whose path is a dataset's mountpoint (`409` for NFS,
  disabled, non-browseable or subfolder shares). The whole delete MUST hold the
  same per-folder lock as create. It MUST preflight the existing dataset-destroy
  guards with the folder's own share excluded (VM-owned datasets,
  app-attached registry records, other overlapping shares, running
  replication/cloud jobs, zvol/pool-root refusals) and refuse with a plain
  preflight error (no `failedStep`/`rolledBack`, no mutations). It captures
  the dataset GUID, then removes only the folder's exact-target snapshot
  schedule(s) — every exact-target Snapshot schedule regardless of `enabled`,
  so no disabled schedule is left dangling — treating a not-found
  removal as already removed and reporting the schedule whose `remove` failed
  (the store's `remove` MUST be transactional: save before committing memory),
  restores only the schedules whose `remove` succeeded using `put_checked`
  (reporting any refused restore), deletes the share through the APPLY_LOCK
  compare-and-delete helper (atomic get/check/delete under one store lock, with
  config-import share writes serialized by the same APPLY_LOCK; typed outcomes
  Missing / Replaced / ApplyFailedRecordRestored / ApplyFailedRecordMissing /
  StoreCorrupt / StoreWriteFailed, with an already-missing share not reported
  as left behind), and destroys the dataset recursively bound to the captured
  GUID (its Keep-versions snapshots and child datasets belong to the folder;
  agent-side hold refusals surface as errors). If schedule removal, share
  deletion or dataset destruction fails, every resource already removed by the
  request MUST be restored (share and schedules) and the failure reported with
  `leftBehind`; an incomplete restore writes `folders.rollback.failed`.
  After a destroy failure the API MUST re-list the datasets and restore the
  share/schedules ONLY when the dataset still has the captured GUID and
  mountpoint; otherwise it MUST NOT restore them and MUST report them in
  `notRestored` (and the same audit detail). If the re-list itself fails (the
  dataset generation cannot be verified), it MUST likewise restore nothing,
  and every `notRestored` entry, the error text and the
  `folders.rollback.failed` audit MUST carry `could not verify the dataset
  generation: <error>`. A failed `restore(previous)` in
  the share handlers MUST be surfaced in the error, never discarded.
  Pre-existing datasets, shares and schedules not owned by the folder MUST NOT
  be touched, and concurrent deletes of the same folder MUST NOT resurrect a
  removed schedule.
  *(tests: `delete_requires_typed_confirmation_and_preserves_resources`,
  `delete_reuses_app_attached_dataset_guard`,
  `delete_reuses_other_share_guard`,
  `delete_refuses_a_share_that_is_not_a_dataset_root`,
  `delete_refuses_nfs_disabled_and_non_browseable_shares`,
  `delete_restores_share_and_schedule_when_destroy_fails`,
  `delete_reuses_share_delete_guard_and_keeps_schedule_on_apply_failure`,
  `delete_is_recursive_and_destroys_child_datasets`,
  `delete_destroy_failure_after_dataset_replacement_does_not_restore`,
  `delete_destroy_failure_after_dataset_disappears_does_not_restore`,
  `delete_destroy_failure_with_unverifiable_generation_reports_why`,
  `delete_removes_disabled_schedules_and_restores_them_on_failure`,
  `delete_reports_a_schedule_remove_save_failure`,
  `concurrent_double_delete_does_not_resurrect_schedule`,
  `folder_routes_are_admin_only`; store/import tests
  `a_failed_remove_save_leaves_the_schedule_in_memory`,
  `config_import::tests::apply_shares_waits_for_the_share_apply_lock`)*
- **FR-EASY-08** — The UI MUST provide an Easy-mode Folders page at `/folders`,
  linked from the Easy navigation entry (Advanced modes keep the existing
  Datasets and Shares pages unchanged), which lists folders and advanced
  datasets, renders the share protocol from `folder.share.protocol`, and
  offers a create wizard seeded from the available pools with the presets
  **Documents**, **Photos**, **Media**, **Backups** and **Time Machine** (the
  last setting the Time Machine flag), the permission choices from FR-EASY-05,
  a **Keep versions** toggle, and the optional Time Machine flag. A failed
  pool load MUST keep the pool cache retryable and show a **Retry** control;
  client-side name validation MUST use its own field error while API errors
  are shown only in the top alert. Wizard failures MUST keep the wizard open
  and show the API's explicit error (including any rollback `leftBehind`
  names). Deleting a folder MUST use a typed confirmation of the exact folder
  name and surface delete failures. The page, wizard and confirmation MUST be
  axe-clean in both themes, verified by the mocked Playwright spec
  `ui/tests/folders.spec.ts` (run in the `mocked` project so no live node is
  required, with a preview-reachability skip guard). *(tests:
  `ui/tests/folders.spec.ts`)*
- **FR-EASY-10** — The UI MUST provide the `/setup` first-run wizard at
  `ui/src/routes/setup/+page.svelte` for admins; non-admins MUST still never
  see it (FR-EASY-04). The steps MUST be Welcome,
  Server basics, Storage, Folders, People, Alerts, Remote access, Backup, Apps
  and Finish. Welcome MUST render System, Storage (free disks and kinds), Apps
  and VM (KVM availability, RAM, cores) health cards from the existing
  `/api/system/version`, `/api/dashboard`, `/api/disks`, `/api/apps`,
  `/api/virt/capabilities` and `/api/virt/vms` endpoints with loading/error
  states and a retry. Every optional step after Storage (Folders, People,
  Alerts, Remote access, Backup and Apps) MUST be skippable, and Finish MUST
  NOT offer a Skip action; done/skipped MUST persist through
  `PUT /api/setup/steps/{step}`, and a reload MUST resume at the first step
  that is neither done nor skipped (Finish when all are).
  Moving between steps MUST move keyboard focus to the step heading, the step
  list MUST expose `aria-current="step"`, step and job progress MUST use
  `aria-live`/`progressbar`, Settings MUST keep the E1 re-run entry, no step
  may use `{@html}` with API data, and the wizard MUST be axe-clean in both
  themes. The Remote access step MUST reuse the shared guided
  `RemoteAccessFlow` (FR-NB-17) behind the `$lib/easy/remoteAccess.ts` seam
  while remaining skippable and resumable. *(tests:
  `ui/tests/setup-wizard.spec.ts` and `ui/tests/remote-access.spec.ts` —
  welcome cards and partial-failure retry, focus moves to each step heading,
  `aria-current="step"`, keyboard stepper activation, resume, skip (optional
  steps only; Finish has no Skip action), the shared remote-access flow in
  step 7, and axe-clean scans of every distinct step
  layout in both themes)*
- **FR-EASY-11** — Server basics MUST edit the server display name and display
  timezone through `PUT /api/system/settings` in a `server` section of
  node-settings.json (schema v7, additive and defaulted; a v5 document MUST
  migrate losslessly with a backup). `displayName` MUST be trimmed, at most 64
  characters and free of control characters; `timezone` MUST be trimmed, empty
  (UTC default) or an IANA-shaped name of at most 64 characters. A bad value in
  any section of a combined `PUT /api/system/settings` body MUST return `400`
  and change nothing. The `server` section MUST be included in
  `GET /api/system/settings` and the config export, and config import MUST
  accept it and report a skip when it differs (API-owned). The timezone MUST
  seed new-schedule defaults (the pool schedule modal derives its default UTC
  run-at from it) and the setup preview; normal timestamp displays remain
  browser-local, the display name is stored for future use, and Talos and every
  stored schedule remain in UTC. *(tests: `node_settings::tests::a_v5_document_gains_server_settings_losslessly`,
  `node_settings::tests::server_settings_are_validated_and_exported`,
  `server::tests::server_settings_round_trip_and_are_validated`,
  `server::config_import::tests::node_settings_skip_report_tracks_guard_changes_and_is_labelled`,
  `node_settings::tests::a_v6_document_keeps_remote_access_and_gains_server_defaults_on_v7_migration`,
  `ui/tests/setup-wizard.spec.ts` — server basics save, `-UTC` rejection,
  DST-boundary `zonedTimeToUtcRunAt` conversion and weekly Asia/Tokyo /
  America/New_York / Europe/Berlin `zonedWeeklyRunAt` conversion)*
- **FR-EASY-12** — The Storage step MUST read `POST /api/setup/plan` and follow
  D11: while a pool exists it MUST show the step as already set up with an
  explanation (Continue keeps it) and MUST only offer import (plus an explicit
  **Start fresh instead** choice); create controls MUST otherwise be shown
  only while no pool exists. It MUST offer importable pools with their
  contents, **Let Naslos decide** ("What matters most?": Most space / Balanced
  / Most protection mapped to the planner's plans), and **Custom** (pick a plan;
  disk groups are shown for reference only). The flow MUST end at an **Almost done** summary showing the
  exact pools, usable bytes and tolerated failures. Consent boxes MUST be
  separate: one erase checkbox per data-bearing disk naming the disk by model
  AND serial (feeding `eraseConsent` by serial), and a keep box when existing
  pools remain. A plan with no data disks MUST send no `eraseConsent`, and an
  unticked disk's serial MUST NEVER be submitted. **Check drives first** MUST
  map to `checkDrives`. *(tests: `ui/tests/setup-wizard.spec.ts` — per-serial
  erase consent, prototype-named serial safety, no erase consent without a tick,
  zero-data plan, import with keep box)*
- **FR-EASY-13** — Start-fresh MUST require typing `start fresh` exactly (no
  case or whitespace normalisation) and MUST require erase consent for every
  data disk in the start-fresh plan, including existing-pool members without
  signatures. Applying MUST send the exact `eraseConsent` serials, `startFresh`
  and `confirm`, plus optional `checkDrives`. A `409` from
  `POST /api/setup/apply` (changed disk/pool or missing consent serial) MUST
  re-plan automatically, clear the consent ticks and typed confirmation, return
  to the storage choice with a clear message, and MUST NOT retry the stale
  token. An expired/invalid consent token (`400`) MUST clear consent and
  refresh the plan automatically; a running-job `409` MUST stay inline without
  clearing the operator's ticks. *(tests: `ui/tests/setup-wizard.spec.ts` —
  start fresh typed confirm, 409 re-plan, running-job 409, expired-token
  refresh)*
- **FR-EASY-14** — After apply the UI MUST show the job's step progress by
  polling `GET /api/setup/jobs/{id}` (progress bar + `aria-live` status, each
  step labelled with its state), mark Storage done on success, and offer a
  back-to-plan path on failure. The post-storage steps MUST use existing APIs:
  Folders creates the Documents, Photos, Media, Backups and Time Machine
  presets through `POST /api/folders`; People adds household users through
  `POST /api/users` with the `naslos_users` group; Alerts reuses the existing
  SMTP/ntfy notification settings components (including test-send); Backup
  describes Buddy and cloud backup and points to Backup after setup. Each
  optional step is skippable per FR-EASY-10.
  *(tests: `ui/tests/setup-wizard.spec.ts` — job progress and transient
  error/404 handling, folders presets and load-error retry, people and
  partial-failure refresh, alerts SMTP save/test-send, skip/backup copy)*
- **FR-EASY-15** — The Apps step MUST define starter packs and filter them
  against the live `GET /api/catalog` snapshot: only charts present in the
  catalog are offered, missing apps are omitted, and a pack with no present
  app is hidden. Installing an offered app MUST open the existing Easy install
  dialog with its catalog defaults. Finish MUST show a per-step progress view
  and call `POST /api/setup/complete` before opening the dashboard.
  *(tests: `ui/tests/setup-wizard.spec.ts` — starter-pack filtering, Easy
  install defaults, finish/complete/dashboard)*
- **FR-EASY-20** — In Easy mode `/` MUST render the Easy Home health cards
  instead of the Advanced dashboard; Advanced mode MUST keep the current
  dashboard unchanged. The cards MUST cover storage health and capacity, the
  last backup (Buddy/cloud/replication, whichever exist), the remote-access
  state, updates (the existing web-upgrader state) and an alerts summary; each
  card MUST show a plain-language status and a "what to do" link to the page
  that resolves it (`/pools`, `/backups`, `/remote-access`, `/system`,
  `/notifications`). The cards MUST compose EXISTING
  read-only endpoints without adding an API or changing RBAC (D10):
  storage/alerts from `GET /api/dashboard` (pool health/capacity, locked
  datasets), the last backup from `GET /api/buddy/jobs`,
  `GET /api/cloud/jobs` (send jobs only) and `GET /api/replication/jobs`
  (latest by `finishedAt`/`startedAt`; a `503` is "not configured", not an
  error), alerts also from `GET /api/system/ups/status` and the admin-readable
  notification channel settings, and updates from `GET /api/system/updates`
  (with a neutral "no update check has run yet" state before the first check,
  and a warn "Update blocked" state showing the reason when a completed check
  returns a non-empty `blocked` other than `no newer release`, never claiming
  "Up to date"). A partial notification-channel failure MUST be noted rather
  than reported as no channel being set up. The Remote access card MUST
  request `GET /api/remote-access/netbird` only for admins (non-admins see
  "Admin only" with no request), show Not set up / Disconnected / Connected,
  and link to `/remote-access`. Every card
  MUST handle loading, error (with Retry) and empty states independently
  without breaking the page. For a baseline user, the backup jobs and updates
  MUST show an "Admin only" status rather than an error, the Alerts card MUST
  note that alert settings are admin only while still reporting
  baseline-readable health issues, and the page MUST NOT request those
  admin-only endpoints. Easy Home MUST be axe-clean in both themes.
  *(tests: `ui/tests/easy-home.spec.ts`)*
- **FR-EASY-21** — In Easy mode `/apps` MUST render a curated catalog grid
  from `GET /api/catalog` (a curated household app order first, other catalog
  entries alphabetically) with a one-step install dialog using
  `GET /api/catalog/{name}` and `POST /api/apps`; Advanced mode MUST keep the
  existing Installed/Catalog/Sources page unchanged. Installs MUST apply the
  manifest's `defaultValues` (plus `baseDomain`, `env: []`, `confirmed: true`)
  and, when at least one folder is selected and the app's schema exposes
  `puid`/`pgid` fields still equal to their schema defaults, MUST apply the
  dataset-owner override (`puid: 10001`, `pgid: 10000`) like the Advanced
  wizard; they MUST require the explicit privileged confirmation for a catalog
  entry marked `privileged: true`, and MUST surface an install failure inline
  without closing the dialog. The dataset picker MUST become a folder picker
  that lists datasets having an enabled, browseable SMB share whose cleaned
  path equals the dataset's cleaned mountpoint (the E4 FR-EASY-06 rule: an
  enabled, browseable SMB share; a non-SMB, disabled or non-browseable share
  does not count, a share rooted in a subfolder does not classify its dataset
  as a folder, and the code-point-smallest share name (Rust `str::cmp` Unicode
  code-point order) names a dataset with several matches), derived UI-side
  from `GET /api/datasets`, `GET /api/shares`
  and `GET /api/datasets/registry` without depending on the `/api/folders`
  endpoint. Each folder MUST map to its registry record by
  normalised `hostPath === mountpoint` and multi-selection MUST be sent as the
  registry record `name`s in `datasets` (never bare ZFS dataset names).
  Folders without a registry record MUST be shown disabled with "Not
  registered for apps — register it in Advanced → Datasets"; datasets whose
  `keystatus` is `unavailable` and shares marked `locked` MUST be shown
  disabled with "Locked — unlock this dataset first"; a private registry
  dataset attached to another app MUST be disabled; and an empty state MUST
  link to `/shares`. The catalog, app detail, folders and domains MUST each
  handle loading, error (with Retry) and empty states; an empty app-detail
  response or `404` MUST show "This app is no longer available in the catalog"
  without Retry.
  *(tests: `ui/tests/easy-apps.spec.ts`)*
- **FR-EASY-22** — Easy Apps MUST present app exposure in plain words per D9:
  "Only at home" (Local), "Home + my devices" (Private) and "Anyone on the
  Internet" (Public), mapped onto the CURRENT exposure flags with no exposure
  API change in this package. Local MUST map to `exposure.localOnly: true` and
  Public to `exposure.localOnly: false` (with the catalog's TLS/auth/subdomain
  and egress defaults; no new `level` field sent; an app with neither TLS nor
  auth stays local-only as a fail-safe); Easy mode MUST default to Local
  until Remote access is connected. The Public description MUST be conditional
  on the catalog's `auth` (never promising Authelia sign-in when `auth` is
  false), and choosing Public for a catalog entry with only one of
  `auth`/`tls` off MUST show the unsafe-exposure warning and require an
  explicit confirmation checkbox before Install is enabled; when both `auth`
  and `tls` are off, BOTH Public and Private MUST be disabled with the hint
  "TLS and login are both off — this app stays on your home network", any
  non-local level MUST be reset, and the fail-safe payload MUST send
  `localOnly: true` with no `level` field.
  A catalog `exposure.level` MUST NOT be adopted wholesale as the Easy default:
  only `level: "private"` seeds Private, and a reported `local`/`public` level
  still defaults to Local. Private (`exposure.level: "private"`) MUST be shown
  disabled with the visible hint "Needs Remote access" until the API reports
  support (`exposure.level` or a `levels` capability list on the exposure
  payload); once reported, enabling it MUST be the single capability check and
  mapping in `ui/src/lib/easy/exposure.ts` and it sends
  `exposure.level: "private"`. FR-NB-13 ships the API support: catalog
  exposure defaults and `GET /api/apps/{name}/exposure` report
  `levels: ["local","private","public"]` and the installed exposure carries
  `level`. Authelia rules MUST remain unchanged at every level and the
  API/RBAC MUST remain unchanged (D10).
  *(tests: `ui/tests/easy-apps.spec.ts`)*


### 3.20 Remote access — NetBird (`FR-NB`)

- **FR-NB-01** — NetBird remote access MUST be API-owned node settings
  (D1): a `remoteAccess` section in the API node-settings document carrying
  the management URL (default NetBird Cloud, `https://api.netbird.io:443`,
  D7), `enabled` and `lastApply`. `GET`, `PUT` and
  `DELETE /api/remote-access/netbird` MUST be admin-only and audited (the GET
  is a security read that produces an audit record); the audit log MUST NOT
  contain the setup key. `DELETE` MUST persist the cleared settings before
  clearing the pending record or observing the disabled state, MUST remove
  the `ExtensionServiceConfig`, purge the setup-key Secret, remove the owned
  `nas.<domain>` management DNS record and dashboard routes (FR-NB-09/10),
  and MUST NOT restore a key-bearing document on any rollback; no route claims server-side
  NetBird peer deletion (D8 stores no API token). The `remoteAccess` section
  of `GET /api/system/settings` MUST carry the secret-free settings fields
  (`enabled`, `managementUrl`, `lastApply`) and NEVER the key.
  *(tests: `put_applies_guardedly_and_replacement_drops_the_key`,
  `delete_stops_the_service_purges_the_secret_and_clears_settings`,
  `delete_settings_failure_does_not_clear_pending_or_observe`,
  `network` route inventory/RBAC tests,
  `netbird_route_keeps_the_key_out_of_argv_audit_and_responses`)*
- **FR-NB-02** — The setup key MUST be stored only in the Secret
  `naslos-netbird-setup` in the key-custody namespace
  (`datasetEncryption.keysNamespace`, default `naslos-keys`) under data field
  `setupKey`. It MUST NOT be returned in any response, logged, put in audit
  parameters, included in an error message, persisted in node settings or
  passed on any argv. Any key-bearing machine-config patch MUST be written to
  a mode-0600 file inside a private mode-0700 temporary directory, read by
  `talosctl` through `@file`, deleted immediately after apply, and its bytes
  zero-filled (and synced, with wipe failures logged) before unlinking on the
  normal path and on partial-write/flush/error paths alike. The setup key is
  wrapped before validation and the key-bearing patch string is held in a
  drop-zeroizing guard, both wiped with a volatile fill plus a SeqCst
  compiler fence so validation errors, handler cancellation and panic still
  wipe them. A pre-existing `NB_SETUP_KEY` in the machine config MUST be
  stripped semantically by parsing the YAML and decoding the netbird
  `ExtensionServiceConfig` environment entries (so an escaped key name such
  as `NB_SETUP\u005fKEY=...` is removed while an unrelated
  `NB_SETUP_KEY_LEGACY=...` is kept) from any persisted or restored snapshot;
  only the netbird document is rewritten and every other document/separator
  (including column-0 `---`/`...` markers with trailing comments or spaces,
  CRLF and final-newline style) stays byte-for-byte. A persisted snapshot that
  cannot be sanitized MUST be
  quarantined without persisting the raw value (resetting `purge_done`,
  `settings_done`, `attempts` and `retry_at`, keeping `replace_done = true`
  and empty `previous_config`), and cleanup MUST still purge the Secret and
  restore settings. The setup key is wrapped before `require_loaded`/key
  validation so those early returns also wipe it. The API MUST NOT read, write
  or print `/var/lib/netbird/config.json`.
  *(tests: `setup_key_validation_bounds_and_charset_without_echoing_the_key`,
  `put_applies_guardedly_and_replacement_drops_the_key`,
  `write_temp_is_0600_in_a_private_directory_and_deletes_on_drop`,
  `write_temp_zero_fills_the_patch_before_unlink`,
  `strip_setup_key_removes_the_key_and_keeps_a_valid_environment`,
  `strip_setup_key_rewrites_only_the_netbird_document`,
  `pre_existing_setup_key_is_stripped_from_the_snapshot_and_never_restored`,
  `sanitize_failure_on_load_quarantines_snapshot_and_still_purges`,
  `load_quarantine_resets_finalizing_flags_and_high_attempts`,
  `patch_errors_never_echo_the_setup_key`,
  `netbird_route_keeps_the_key_out_of_argv_audit_and_responses`)*
- **FR-NB-03** — `PUT /api/remote-access/netbird` MUST bound (maximum 256
  characters) and charset-check the setup key without echoing it, and MUST
  validate the management URL before any Secret or machine-config write:
  https only, origin only (no credentials, query, fragment or path), and an
  SSRF guard rejecting private, loopback, link-local, CGNAT and other
  non-routable addresses (including hostnames resolving to them, through a
  testable resolver seam) unless the explicit `allowPrivateManagementUrl`
  opt-in is set. A canonical IPv6 management origin MUST keep its brackets in
  both the stored URL and the environment value. The apply document MUST carry
  `NB_SETUP_KEY` and, only for a non-default management URL,
  `NB_MANAGEMENT_URL`; it MUST NEVER set `NB_ADMIN_URL`. *(tests:
  `management_url_validation_enforces_https_origin_and_ssrf_rules`,
  `dns_name_resolving_to_a_private_address_is_rejected`,
  `ipv6_management_urls_are_rebracketed_in_the_stored_url_and_env`,
  `document_builders_produce_the_required_shapes`,
  `put_custom_management_url_sets_nb_management_url_only_then`)*
- **FR-NB-04** — The enrolment document MUST be applied through the existing
  `TalosClient::patch_config` path with the guarded `--mode=try` and watchdog
  pattern: a prior document snapshot is persisted (without the key), a
  no-reboot pre-patch adds the certSAN, the `netbird` document is applied in
  `try` mode, and a failure, missing `wt0` within the guard window, or
  replacement failure MUST revert the prior full document (and prior
  settings) and purge the Secret. Every pending change record MUST have a
  stable id and the watchdog MUST re-read and match that id (and phase) under
  the shared mutation lock before reverting, replacing, purging or clearing
  anything. All full-machine-config mutations across FR-NET (`start`,
  watchdog, revert) and remote access (PUT, DELETE, watchdog) MUST be
  serialised by one shared node-config mutation lock, and the two surfaces
  MUST refuse each other with `409` while a change is pending. Cleanup stages
  (replace, purge, settings) MUST be persisted per stage and completed stages
  MUST NOT be re-applied on retry. Pending state MUST NOT clear until every
  required stage succeeds. Retries MUST use bounded exponential backoff
  (2 s doubling to 120 s) with an attempt cap (8); on exhaustion the record
  MUST enter a terminal `failed` state that emits `remote_access_cleanup_failed`,
  stops blocking FR-NET, keeps the API status readable, and makes PUT return
  `409` pointing at DELETE; DELETE MUST force-clear a terminal `Failed` record
  after surfacing the error so the operator always has an API path out, while
  leaving retryable `Finalizing`/`Reverting` records (with their stage flags
  and attempt budget) for the watchdog. An interrupted persisted
  `Applying`/`Verifying` record MUST recover on restart. `DELETE` MUST remove
  the document with a guarded patch that restores a key-free snapshot if the
  patch, purge or settings write fails; a failed rollback MUST surface both
  errors and preserve the existing record's target, stage flags and attempts
  (counting the rollback failure against its budget) or build a snapshot
  recovery record only when no record existed, and force-clear only a `Failed`
  record. *(tests:
  `put_reverts_the_snapshot_and_purges_the_key_on_apply_failure`,
  `guarded_timeout_reverts_and_purges_the_key`,
  `replacement_failure_reverts_and_purges_the_key`,
  `stale_watchdog_tick_does_not_revert_a_live_put`,
  `stale_verifying_tick_ignores_delete_and_a_new_put`,
  `remote_and_network_mutations_are_serialised_and_mutually_refused`,
  `revert_purge_failure_keeps_reverting_pending_and_retries`,
  `revert_settings_failure_skips_completed_replace_and_purge_stages`,
  `cleanup_backoff_is_exponential_and_capped`,
  `persistent_purge_failure_reaches_failed_unblocks_network_and_delete_clears`,
  `delete_failure_restores_the_previous_document`,
  `delete_purge_failure_restores_a_key_free_snapshot`,
  `delete_rollback_failure_surfaces_both_errors_and_preserves_retry`,
  `delete_rollback_failure_preserves_existing_record_target_flags_and_attempts`,
  `delete_rollback_success_keeps_retryable_finalizing_and_reverting_records`,
  `delete_force_clears_a_failed_record_even_when_rollback_fails`,
  `api_restart_recovers_a_persisted_applying_record`,
  `api_restart_recovers_a_persisted_verifying_record`,
  `netbird_route_keeps_the_key_out_of_argv_audit_and_responses`)*
- **FR-NB-05** — Once enrolment succeeds (`wt0` has an address), the API MUST
  drop `NB_SETUP_KEY` by REPLACING the document in one no-reboot patch: a
  delete-selector document for `ExtensionServiceConfig` `name: netbird`
  followed by a fresh document with a non-empty environment
  (`NB_LOG_LEVEL=info`, plus `NB_MANAGEMENT_URL` for a custom server; never
  `NB_SETUP_KEY`), avoiding strategic-merge `environment` concatenation, and
  then purge the Secret. The Secret purge and completion settings write MUST
  be retried per-stage while pending in a finalizing state with the same
  bounded backoff/terminal state; pending MUST NOT clear if either fails. The
  in-flight pending record MUST store the post-patch apply timestamp used for
  `lastApply` (including finalize and restart recovery). A re-apply with an
  existing document MUST also replace rather than append. *(tests:
  `document_builders_produce_the_required_shapes`,
  `put_applies_guardedly_and_replacement_drops_the_key`,
  `put_custom_management_url_sets_nb_management_url_only_then`,
  `purge_failure_keeps_finalizing_pending_and_retries`,
  `finalize_settings_failure_keeps_pending_and_retries`,
  `api_restart_recovers_a_persisted_verifying_record`)*
- **FR-NB-06** — `GET /api/remote-access/netbird` MUST report `enabled`,
  `managementUrl`, the `ext-netbird` service state (`running`, `stopped` or
  `absent` from `TalosClient::services()`), the `wt0` NetBird IP (from
  `addresses()`/`addresses_by_link()`), `connected` (service running AND a
  `wt0` address), `lastApply` (the post-patch timestamp), `lastPoll`,
  `setupKeyPending`, `cleanupFailed` (true while a terminal Failed cleanup
  record awaits DELETE to clear it), the selected `managedDomain` and `managementHostname`
  (`nas.<domain>` when a managed DNS domain exists), the primary
  `dashboardUrl` (managed hostname when present, else the raw NetBird IP),
  `rescueDashboardUrl` (`https://<netbird-ip>` when connected),
  `managementDns` (the persisted record ownership/status/error document,
  including the record's `credentialsSecret`/safe-filtered `providerConfig`
  identity, `refreshPending` flag and error so cleanup can use the old
  provider without exposing legacy credential fields), `managementRouteError`,
  `managementCertSanError` and `managementAutheliaError` (last route, certSAN
  or raw-IP Authelia sync reconcile failures, or null); a GET MUST be
  read-only (reconciliation belongs to the poll/domain/DELETE paths); it MUST
  NEVER return the key. *(tests:
  `status_mapping_covers_running_stopped_absent_and_wt0`,
  `put_applies_guardedly_and_replacement_drops_the_key`,
  `netbird_route_keeps_the_key_out_of_argv_audit_and_responses`,
  `management_dns_creates_on_connect_updates_on_ip_change_and_deletes_on_disconnect`,
  `management_dns_is_never_created_without_a_managed_domain_and_offers_ip_rescue`)*
- **FR-NB-07** — `nas.<managed-domain>` MUST be added to `machine.certSANs`
  through the guarded certSAN path only when a managed domain exists and the
  name is not already covered by `machine.certSANs` or the node
  hostname/FQDN, and the prior certSAN list MUST be part of the revert
  snapshot. A node without a managed domain MUST get no new certSAN and only
  rescue access by IP (D8). Only a SAN the API itself added is owned and later
  removed (a pre-existing SAN MUST survive disable/domain change), and the
  machine config MUST be re-verified on a bounded cadence (every sixth poll)
  to repair an out-of-band removal. *(tests:
  `cert_san_is_added_only_for_an_uncovered_managed_domain`,
  `preexisting_cert_san_is_never_claimed_or_removed`,
  `cert_san_is_reverified_and_repaired_after_out_of_band_removal`,
  `put_reverts_the_snapshot_and_purges_the_key_on_apply_failure`)*
- **FR-NB-08** — While remote access is enabled, a bounded periodic status
  poll MUST raise `remote_access_lost` when `wt0` or `ext-netbird` goes down
  and `remote_access_restored` when it comes back, without repeating an alert
  for an unchanged state, during an in-flight guarded apply, or across the
  post-enrolment document-replacement restart (a 10–30 s settle window keeps
  observations suppressed until the minimum wait passes and connected is
  observed, or the settle deadline passes). Settle completion MUST derive the
  alert baseline from the actual live observation (so re-enrolment after a
  recorded loss emits `remote_access_restored` and a still-down completion
  does not duplicate `remote_access_lost`) and MUST be atomic with the pending
  check/observe so a status read that started before completion cannot emit a
  stale transition. A failed live status read at settle completion MUST keep
  the existing baseline and emit no transition. Terminal cleanup failure MUST
  raise `remote_access_cleanup_failed`. `REMOTE_ACCESS_POLL_SECONDS` MUST be bounded
  (default 10 s, clamp 2–300 s) and the guarded-apply watchdog MUST still
  advance inside the `try` window independently of that poll. The v5→v6
  settings migration MUST preserve all existing sections and back up the v5
  document. *(tests: `alert_transitions_only_fire_on_enabled_changes`,
  `bounded_poll_interval_clamps_to_two_through_three_hundred_seconds`,
  `post_enrolment_restart_does_not_emit_false_alerts`,
  `complete_settle_derives_baseline_from_observation_and_emits_restored`,
  `reenrolment_after_a_recorded_loss_restores_the_true_baseline`,
  `settle_completion_discards_a_stale_status_sample`,
  `settle_deadline_failed_live_read_keeps_baseline_and_emits_no_alert`,
  `cleanup_backoff_is_exponential_and_capped`,
  `a_v5_document_migrates_to_v7_with_remote_access_and_server_defaults_and_backup`,
  `alert_spec` event/severity assertions; integration test route flow)*
- **FR-NB-09** — With a managed DNS domain (a Domains record whose provider is
  `ovh` or `cloudflare`) and remote access enabled and connected with an
  IPv4 `wt0` address, the API MUST publish `nas.<domain>` as an **A** record
  pointing at the NetBird IP through the existing managed DNS provider and
  its cert-manager credentials (OVH ZoneDNS with TTL 0 and zone refresh;
  Cloudflare `proxied:false` with TTL auto). Ownership and adoption MUST
  follow FR-DNS-09: only a platform-created record is updated/deleted; an
  existing matching A record is adopted (`owned:false`) and never deleted;
  any other record at the name (different unowned A, CNAME, …) MUST be left
  untouched and reported as a DNS error. The record MUST reconcile when the
  NetBird IP changes (re-enrolment or account range change), when the
  managed domain changes, and MUST be deleted on disconnect, remote-access
  disable/DELETE, or domain removal (before the domain credentials go away).
  It MUST NEVER be published while disconnected/disabled or when no managed
  DNS domain exists, DNS failures MUST NOT fail connect/disconnect, and the
  persisted error MUST be surfaced in `GET /api/remote-access/netbird`
  `managementDns.error` and retried on the poll cadence. The fast path MUST
  re-query the provider on a bounded cadence (every sixth poll) so an
  out-of-band delete/edit/conflict is detected and corrected or reported.
  A refresh failure after create/update MUST return an error state carrying
  the NEW record id, ownership, zone, fqdn and target (never adopt it as
  foreign), with `refreshPending` forcing refresh retries on the following
  reconciles until it succeeds; a previous owned record on a domain move MUST
  still be deleted even if the new record's refresh is pending. The persisted
  `DnsState` MUST snapshot `provider`, `zone`, `recordId`, `credentialsSecret`
  and safe-filtered `providerConfig` (MUST omit legacy secret/credential-looking
  values from persistence and API responses); cleanup MUST use that old
  identity even if the domain record changed, and a legacy state that
  cannot be identified MUST be released instead of permanently blocking
  DELETE. Config import MUST run the same cleanup-before-overwrite under the
  reconcile lock (skipping/failing the domain change on cleanup failure).
  A failed error state MUST preserve the previous record's identity
  (`fqdn`/`provider`/`baseDomain`/`zone`/`recordId`/`owned`), never
  overwriting it with the desired record's identity. Changing a domain's
  provider or credentials MUST delete the owned management record with the
  OLD provider/credentials BEFORE overwriting them (aborting 502 on failure),
  and a domain DELETE MUST delete it before cert-manager/the domain store and
  abort 502 on failure. The reconciler MUST only ever manage this single
  `nas.<domain>` A record and MUST NOT publish a public A/CNAME record for a
  Private app host (Private exposure is FR-NB-14).
  *(tests: `management_dns_creates_on_connect_updates_on_ip_change_and_deletes_on_disconnect`,
  `management_dns_is_never_created_without_a_managed_domain_and_offers_ip_rescue`,
  `management_dns_publishes_only_the_nas_a_record`,
  `management_dns_adopts_without_deleting_and_surfaces_conflicts_and_errors`,
  `delete_removes_the_owned_management_dns_record_and_retries_on_failure`,
  `management_a_record_is_created_adopted_updated_and_conflict_checked`,
  `a_record_planning_follows_ownership_and_adoption_rules`,
  `ovh_records_create_update_and_delete`, `cloudflare_records_are_unproxied_and_updated`,
  `out_of_band_dns_delete_edit_and_conflict_are_detected_on_bounded_verify`,
  `provider_change_deletes_the_old_owned_record_before_overwriting`,
  `provider_change_to_an_unsupported_provider_and_domain_move_cleanup`,
  `deleting_a_domain_aborts_on_dns_cleanup_failure_before_removal`,
  `error_state_preserves_the_previous_record_identity`,
  `refresh_failure_keeps_created_record_owned_and_deletable`,
  `refresh_failure_on_update_is_retried_until_ok`,
  `provider_config_serialization_filters_legacy_credentials`,
  `secret_write_failure_after_cleanup_restores_secret_and_recreates_record`,
  `domain_store_upsert_failure_after_cleanup_restores_secret_and_recreates_record`,
  `config_import_upsert_failure_after_cleanup_reconciles_the_old_record`,
  `identity_domain_uses_the_persisted_provider_and_secret`,
  `config_import_provider_change_cleans_up_before_overwrite`,
  `legacy_provider_mismatch_state_is_released_so_delete_is_not_blocked`,
  `provider_change_decision_tracks_resolved_credentials_and_config`,
  `same_provider_credential_rotation_deletes_the_old_record_before_writing`,
  `status_is_read_only_and_does_not_trigger_dns_reconcile`,
  `overlapping_reconciles_are_serialized_into_one_create`,
  `delete_serializes_with_inflight_reconcile_and_stale_live_cannot_recreate`)*
- **FR-NB-10** — The API MUST render IngressRoutes for `nas.<domain>` to the
  UI, the API and the Authelia portal (plus an HTTP→HTTPS redirect) in the
  platform apps namespace, targeting the release-namespace Services
  cross-namespace, using the managed domain's wildcard TLS Secret (which
  covers `nas.<domain>`). Every route MUST carry a Traefik `ipAllowList`
  whose `sourceRange` contains ONLY the LAN CIDR(s) (`networkPolicy.ingressPluginsCIDR`)
  plus the NetBird CIDR(s) (`networkPolicy.netbirdCIDR`, default
  `100.64.0.0/10`: RFC 6598 CGNAT, not public, covers account-range changes),
  and the protected routes MUST keep `strip-client-identity` before
  forwardAuth and the cross-namespace `proxy-identity` middleware before the
  API, with forwardAuth pinned to `https://<domain>/authelia/`. The Authelia
  session cookie for `<domain>` (primary or a promoted SSO domain) MUST cover
  `nas.<domain>`, and Authelia MUST have a `group:naslos_admins` `two_factor`
  rule AHEAD of every `one_factor` catch-all for every SSO domain's apex
  (non-primary) and wildcard `*.<domain>` (covering `nas.<domain>` and app
  subdomains), including promoted domains. The `/api` route MUST exclude
  `/api/metrics` (`!PathPrefix('/api/metrics')`), and no `nas.<domain>` route
  may match `/api/metrics`, `/traefik` or `/mcp`; those stay on the primary
  host's existing routes (the primary `/api` route still matches `/api/metrics`
  behind Authelia as before; metrics/traefik/MCP are not exposed on the remote
  host). The portal route's Service MUST use the configured
  `authelia_namespace`. The chart's `networkPolicy.ingressPluginsCIDR`,
  `publicIngressCIDR`, `nfsClientCIDR`, `nodeCIDR`, `apps.localOnlyCIDR` and
  `netbirdCIDR` MUST accept a scalar or a list (backwards compatible), render
  all entries into NetworkPolicy `ipBlock`/`sourceRange` arrays, and admit the
  NetBird CIDR to Traefik's NetworkPolicy (and optional host firewall
  443/50000) so a LAN-only profile reaches the dashboard. *(tests:
  `remote_dashboard_route_renders_ui_api_portal_and_allowlist`,
  `portal_service_uses_the_distinct_authelia_namespace`,
  `raw_ip_rescue_route_uses_default_tls_and_netbird_allowlist`,
  `local_only_accepts_a_cidr_list_for_source_range`,
  `cookie_and_rule_cover_nas_subdomain_for_primary_and_promoted_domains`,
  `admin_two_factor_rules_precede_every_one_factor_catch_all`,
  `cidr_overrides_keep_scalar_and_list_values`, `check_network_policies`;
  chart helm template/lint)*
- **FR-NB-11** — Without a managed domain, or when remote access is
  disconnected, no DNS record is published; the status MUST expose
  `managedDomain: null` and the raw NetBird IP `dashboardUrl` /
  `rescueDashboardUrl`. When connected with a NetBird IP the API MUST render a
  raw-IP dashboard route (`Host(<netbird-ip>)`) for UI/API/Authelia/redirect
  in the platform apps namespace, allowed ONLY from the NetBird CIDR(s), with
  Traefik's default certificate (accept the certificate warning), and remove
  it on disconnect/disable. The connected raw NetBird IP MUST also be wired
  as an exact-host Authelia session cookie and access-control rules (admin
  `two_factor` ahead of `one_factor`, no wildcard) in the runtime fragments,
  updated on connect/IP change and removed on disconnect/disable, so the
  raw-IP dashboard can complete login; the raw-host sync MUST be retried on
  every reconcile until it succeeds and its failure MUST be surfaced as
  `managementAutheliaError` (connect, IP change and disconnect). The
  desired/applied raw host and error MUST be persisted in
  `REMOTE_ACCESS_STATE` so a pending addition or stale-host cleanup survives a
  restart and is reconciled at startup. The Easy Home remote-access card MUST
  be admin-gated (no request for non-admins), explain that no DNS name can be
  published without a managed domain, and offer the raw-IP dashboard URL and
  the raw-IP Talos API endpoint `<netbird-ip>:50000` as rescue access.
  *(tests: `management_dns_is_never_created_without_a_managed_domain_and_offers_ip_rescue`,
  `raw_ip_rescue_route_uses_default_tls_and_netbird_allowlist`,
  `raw_ip_host_gets_an_exact_cookie_and_no_wildcard_rules`,
  `raw_netbird_ip_is_wired_into_authelia_and_removed_on_disconnect`,
  `raw_sso_sync_failures_retry_and_are_surfaced_for_connect_ip_change_and_disconnect`,
  `raw_sso_pending_cleanup_survives_restart`,
  `status_and_state_file_redact_legacy_provider_config_credentials`,
  `ui/tests/easy-home.spec.ts` rescue and non-admin cases)*
- **FR-NB-12** — The Talos machine-config patch for the VM and the installer
  template MUST pin etcd `advertisedSubnets` and `listenSubnets` to the node's
  LAN subnet via an `EtcdMemberConfig` document (in addition to kubelet
  `nodeIP.validSubnets`) so once `wt0` exists the control plane never
  advertises its etcd peer URL on the NetBird overlay and a later disconnect
  does not force an address re-pick. Talos v1.15 emits `EtcdCAConfig` +
  `EtcdMemberConfig` and rejects a legacy `cluster.etcd` block alongside them,
  so both patches MUST NOT carry `cluster.etcd`. CertSAN, status, management DNS and routes MUST all derive from
  the same selected managed DNS domain, and the guarded `machine.certSANs`
  list MUST reconcile (add/remove/swap, with a previous-list revert snapshot
  and `managementCertSanError` on failure) after enrolment when domains are
  added/removed/providers change/promoted. The bootstrap audit MUST assert the
  `EtcdMemberConfig` document carries both etcd fields in
  `bootstrap/vm/naslos-vm.yaml` and the installer template, that no legacy
  `cluster.etcd` block is present, and the installer render script MUST keep
  `{{NODE_SUBNET}}` intact. *(tests:
  `cert_san_uses_the_same_managed_domain_and_reconciles_domain_changes`,
  `cert_san_is_added_only_for_an_uncovered_managed_domain`,
  `preexisting_cert_san_is_never_claimed_or_removed`,
  `cert_san_is_reverified_and_repaired_after_out_of_band_removal`,
  `watchdog_revert_serializes_against_reconcile_and_wins`,
  `scripts/audit.sh` `check_talos_patch`,
  `scripts/render-installer-template.sh --check`; `talosctl gen config`
  patch rendering during implementation)*
- **FR-NB-13** — App exposure MUST carry the D9 level
  `exposure.level: "local" | "private" | "public"` (FR-NB-13). Existing
  records without `level` MUST migrate on load: a public exposure or an app
  with a public DNS record becomes `public`, `localOnly: true` becomes
  `local`, and anything else maps to the closest existing behaviour (`public`
  route); the legacy flags MUST be preserved on load and `localOnly` MUST stay
  reported/derived (`true` only for Local). `POST /api/apps` and
  `GET|PUT /api/apps/{name}/exposure` MUST accept and return `level` while
  keeping legacy clients that send only `localOnly` working; `localOnly: false`
  maps to Public and `localOnly: true` to Local. The catalog exposure defaults
  and the exposure GET response MUST report the capability
  `levels: ["local","private","public"]` so the Easy seam (FR-EASY-22) enables
  Private. Private exposure MUST require TLS and an app with both auth and TLS
  off MUST stay Local. Moving an app between levels MUST reconcile its DNS
  record and route/allowlist idempotently (FR-NB-14/15). Config export (DM-9)
  MUST include `level` and import MUST accept old exports without it.
  *(tests: `legacy_exposure_records_migrate_to_levels_without_losing_flags`,
  `exposure_patch_level_syncs_the_legacy_flag_and_forces_local_when_both_off`,
  `private_exposure_requires_tls`,
  `catalog_exposure_reports_the_supported_levels_capability`,
  `store_loads_legacy_records_with_levels_and_keeps_local_only`,
  `exposure_projection_always_has_every_dm9_field`)*
- **FR-NB-14** — A Private app MUST keep its existing local hostname for LAN
  clients and MUST publish ONLY an **A** record
  `<subdomain>.<selected-managed-domain>` pointing at the connected NetBird
  IPv4 through the managed DNS provider (D8). It MUST NEVER publish or update
  a public CNAME/record for a Private app in any state, including while
  disconnected, disabled, conflicted or at startup before the first live
  remote-access observation (which MUST preserve the persisted record instead
  of deleting it). The record is published ONLY while remote access is enabled
  and connected with a valid NetBird IPv4 and a selected managed domain; on
  disconnect, disable/DELETE, removal of the managed domain, or a level change
  away from Private the owned record MUST be deleted using its saved identity
  and credentials. Ownership/adoption/conflict MUST follow FR-DNS-09: a
  pre-existing matching A is adopted (`owned:false`) and never deleted, any
  other record at the name is left untouched and surfaced as a DNS error, and
  an IP change updates the owned A in place. Level changes MUST reconcile the
  old owned record: a same-hostname type/provider change MUST delete the owned
  old record before planning the new one, while a different-hostname rename,
  managed-domain move or Public→Private switch MUST keep the old record until
  the new record exists and delete it afterwards; a failed new create MUST
  leave the old owned record intact. Failed deletes MUST be queued in
  `pendingCleanup` (preserving any existing chain when a same-name pre-delete
  fails) and retried on the catalog cadence together with failed and
  `refreshPending` states. DNS failures MUST NOT fail exposure changes or
  the remote-access hook. Domain-scoped cleanup MUST remove only records
  whose saved `baseDomain` matches the removed domain (falling back to the
  app base only for legacy empty states), MUST delete matching
  `pendingCleanup` entries without touching a live record on another domain,
  and MUST run before a domain's provider/credentials Secret is overwritten
  (upsert and config import). On failure: an owned-app DNS cleanup failure,
  managed-record failure, a domain-DELETE `certs.delete` failure, or a
  domain-store delete persistence failure aborts domain DELETE/PUT with
  502/500 as appropriate (domain-delete cert/store aborts also re-apply the
  Certificate/Issuer); a credentials Secret write failure returns 400; a PUT
  certificate-apply failure is recorded in `lastError` while the request
  succeeds, and config import records it as a per-domain warning; config
  import marks a failed domain `Outcome::Failed` in its HTTP 200 report. Every
  abort/rollback path (cleanup failure, managed-record or cert failure,
  Secret/store/import failure) MUST re-reconcile the affected app records with
  the old credentials so no owned record is left deleted (a domain-store
  delete failure restores the in-memory entry first; domain-delete cert/store
  aborts re-apply the current stored Certificate/Issuer and every rollback
  restores app DNS while still under the reconcile lock, never from a stale
  snapshot or after the domain is gone, dropping the lock only before
  `reconcile_now`; domain DELETE also decides the post-delete SSO sync from
  the under-lock re-read `sso` value, not the pre-lock snapshot).
  A live owned/management delete that removed the provider record but failed
  the zone refresh keeps a retryable `refreshPending` state on that state
  (`reconcile_no_record`/`delete_management_record`/`clear_owned`/
  `remove_owned_records_for_domain`) that retries only the refresh (no second
  delete) and clears on success; same-name pre-delete failure states and
  `pendingCleanup` entries keep their saved identity, including after a
  delete that succeeded but whose zone refresh failed, so every reconcile
  path re-attempts the idempotent delete (tolerating an already-removed
  record) before refreshing; a successful cleanup retry clears the stale
  error status/timestamp on a kept live state, and a domain
  rotation/removal MUST retry a refresh-pending state (aborting on
  failure) before changing credentials. `POST /api/apps/{name}/dns/reconcile`
  MUST gate Private apps through the same host-conflict/route-validation/lock/
  withheld flow as automatic reconciliation. A successful rotation MUST re-create Private A
  records (including apps whose base domain differs from the managed domain)
  via `reconcile_dns_for_domain`, which MUST also select Private apps whose
  selected managed domain matches AND gate them through the same host-conflict
  and route validation/withholding flow as `reconcile_private_apps` (a
  conflicting or validation-failing Private app stays withheld/cleared). When a
  new record's zone refresh fails after create (Public or Private), the new
  identity MUST be kept with `refreshPending` and the old owned identity
  queued for deletion; an old `recordId` MUST be used for ownership only when
  fqdn, zone and provider all match (ids repeat across zones); and a
  domain-scoped removal that deletes the last owned/pending entry MUST clear
  the state while preserving an adopted live identity on another domain.
  Private DNS is withheld in one layer using the fresh persisted record so a
  stale snapshot cannot re-write an old identity. *(tests:
  `private_rename_create_failure_preserves_old_record_and_deletes_it_after_success`,
  `same_name_pre_delete_failure_preserves_the_pending_cleanup_chain`,
  `catalog_retry_reconciles_error_refresh_pending_and_pending_cleanup_states`,
  `remove_domain_deletes_only_the_live_record_on_the_removed_domain`,
  `remove_domain_handles_pending_entries_without_touching_another_live_domain`,
  `remove_domain_falls_back_to_the_app_base_for_legacy_empty_state`,
  `remove_domain_clears_state_when_only_a_pending_entry_was_removed`,
  `clear_owned_deletes_the_live_record_and_keeps_failed_cleanup`,
  `private_rename_refresh_failure_still_queues_old_record_for_deletion`,
  `public_rename_refresh_failure_keeps_new_identity_and_queues_old`,
  `foreign_record_reusing_the_old_id_at_a_new_fqdn_is_never_updated`,
  `remove_domain_preserves_an_adopted_live_identity_on_another_domain`,
  `private_app_records_are_cleaned_before_a_credential_rotation_overwrites_the_secret`,
  `private_level_publishes_only_an_a_record_to_the_netbird_ip_never_a_cname`,
  `private_level_is_published_only_while_connected_with_ip_and_managed_domain`,
  `private_ip_change_updates_the_a_record_and_disconnect_removes_the_owned_record`,
  `private_level_adopts_matching_a_and_surfaces_conflicts_without_overwriting`,
  `level_changes_reconcile_records_and_clean_up_the_old_owned_identity`,
  `private_to_public_cleanup_failure_is_queued_or_preserved_on_collision`,
  `private_reconcile_before_first_observation_preserves_the_record`,
  `retry_cleanup_preserves_an_adopted_live_record`,
  `retry_cleanup_clears_stale_error_after_pending_cleanup_succeeds`,
  `locked_pending_refresh_failure_keeps_identity_for_unlock_reconcile`,
  `domain_delete_reapplies_the_current_domain_after_a_concurrent_upsert`,
  `domain_delete_store_abort_reapplies_the_current_domain_after_a_concurrent_upsert`;
  `scripts/audit.sh` `check_private_exposure_no_public_record`)*
- **FR-NB-15** — A Private app route MUST keep the existing local hostname and
  add the Traefik route for `<subdomain>.<selected-managed-domain>` (or one
  combined route when they are the same host) with a Traefik `ipAllowList`
  whose `sourceRange` is `[LAN CIDRs, NetBird CIDRs]` (LAN from
  `EXPOSURE_LOCAL_ONLY_CIDR`, NetBird from `networkPolicy.netbirdCIDR` /
  `REMOTE_ACCESS_NETBIRD_CIDRS`, default `100.64.0.0/10`), reaching the app's
  Service cross-namespace. Distinct hosts MUST be separate per-host
  IngressRoutes: `<name>` for the base-domain host and `<name>.private` for
  the managed-domain host (the `.` makes the name invalid as a release name,
  so an app literally named `<name>-private` is never touched; routes carry
  app/managed-by/role labels, and any pre-label legacy `<name>-private` route
  is removed manually rather than blanket-deleted). Each route MUST
  use the wildcard TLS Secret resolved for that host's domain
  (`tls_secret_for(base_domain)` vs `tls_secret_for(managed_domain)`), and
  each host's forwardAuth `authelia_url` MUST point at that host domain's
  Authelia portal (separate middleware names for base vs managed). Because
  Authelia cookies/rules only cover SSO domains, an authenticated Private host
  whose managed domain differs from the base domain MUST require the managed
  domain to be in the SSO domain list (reject the route otherwise). The extra
  route MUST be deleted when the hosts collapse, the app leaves Private or the
  managed domain goes away, and ANY validation/render failure MUST withdraw
  the app's existing routes so a stale managed-host route never keeps
  serving. The encrypted-dataset lock/unknown withdrawal MUST run before the
  host-conflict check, withdraw only the route (no DNS publish), and record
  the app as withheld so repeated key-state ticks are no-ops; while withheld it
  MUST still delete/queue an owned Private A when no record is desired
  (disconnect/disable/no managed domain, leaving `!known` untouched) and retry
  pendingCleanup/refreshPending without publishing when connected, even when
  the route-withdrawal call errors (reporting the combined error). A host
  conflict MUST withdraw the conflicting route and delete/queue the stale
  owned Private A record using its saved identity (surfacing the conflict on
  the app) rather than leaving old route/DNS live, and a validation failure
  withdraws the routes and withholds Private DNS.
  Every Private route (catch-all and protected path) MUST carry the
  allowlist; it MUST NEVER render an un-allowlisted/public route or
  `0.0.0.0/0` and MUST refuse to render when the LAN or NetBird CIDR list is
  empty or TLS is off. The managed Private host MUST participate in app
  host-uniqueness checks alongside the local host (Store upsert/update,
  install and exposure edits) and be revalidated when the selected managed
  domain changes. Local routes keep the LAN-only allowlist; Public keeps the
  existing un-allowlisted route and CNAME path. Disconnecting remote access
  removes the Private DNS record while LAN access remains on the local name.
  *(tests:
  `private_route_allows_lan_and_netbird_cidrs_and_keeps_the_local_host`,
  `private_route_never_renders_a_public_allowlist_or_collapses_hosts_it_shares`,
  `private_route_requires_lan_and_netbird_cidrs`,
  `spec_for_resolves_per_domain_tls_secrets_and_auth_domains`,
  `local_route_uses_only_the_lan_allowlist_and_public_has_none`,
  `legacy_local_only_spec_still_renders_the_lan_allowlist`,
  `private_managed_host_takes_part_in_host_uniqueness`,
  `managed_domain_change_revalidates_private_host_collisions`,
  `private_route_name_never_collides_with_an_app_named_foo_private`,
  `validation_failure_withdraws_existing_routes`,
  `conflict_withholds_route_and_clears_private_dns`,
  `locked_dataset_withdrawal_precedes_host_conflict`,
  `locked_private_app_cleans_owned_dns_on_disconnect_and_managed_domain_removal`,
  `locked_private_app_cleans_dns_when_route_withdrawal_fails`,
  `private_app_records_are_cleaned_before_a_credential_rotation_overwrites_the_secret`)*
- **FR-NB-16** — The remote-access connect/disconnect/NetBird-IP/selected-domain
  reconcile hooks MUST update the shared exposure snapshot and reconcile all
  Private apps' DNS records and routes automatically; the same hook MUST be
  reused by the poll cadence and MUST be a no-op when the snapshot is
  unchanged (no provider calls every poll). A level change on a running app
  MUST reconcile that app's DNS record and route immediately. The shared
  snapshot MUST start with `known: false` so startup reconciliation cannot
  delete existing Private records before the first live NetBird observation.
  *(tests:
  `remote_exposure_changes_reconcile_private_apps_on_change_only`,
  `reconcile_private_apps` matrix tests in `dnsrecords::private_exposure_tests`)*

- **FR-NB-17** — The UI MUST provide the shared guided Remote access flow at
  `/remote-access` (linked from the Easy and Advanced navigation and the Easy
  Home card) and as setup wizard step 7, working in both Easy and Advanced
  modes. It MUST be admin-only: a non-admin MUST see a clear admin-only message
  with no NetBird API request and no actions. The flow MUST: link to NetBird
  account creation (`https://app.netbird.io` / `https://netbird.io`); instruct
  a one-off or limited-use setup key auto-assigned to the `naslos` group with
  the recommended policy (never use the built-in `All` group; TCP 443 to
  `naslos`; optional TCP 50000 for admin devices only); accept an optional
  `https://` management URL with the private-network SSRF opt-in
  (`allowPrivateManagementUrl: true`) sent only when explicitly checked; keep
  the setup key input `type="password"`, never echo/log/place it in URLs, and
  clear it from component state on submit; show a pending state while
  `ext-netbird` starts and poll `GET` until `connected`/`netbirdIp` appears,
  never telling the user a reboot is required; show status
  (connected/disconnected/not set up, NetBird IP, service state,
  `lastApply`/`lastPoll`, managed `https://nas.<domain>` dashboard URL, or the
  raw-IP rescue URL plus `<netbird-ip>:50000` Talos API address with the D8
  certificate-warning caveat when no managed domain exists), and surface
  `managementDns.error`, `managementRouteError`, `managementCertSanError`,
  `managementAutheliaError`, `setupKeyPending` and `cleanupFailed`; require
  confirmation for Disconnect (`DELETE`) and state that server-side peer
  removal needs a NetBird API token which Naslos does not store; explain that
  the key is removed after enrolment and requested again only if the
  peer/login is invalidated; and show "Add a phone or laptop" steps with
  official client links and the managed-domain/rescue caveat. Connected UI and
  live fields MUST be gated on `enabled` (stale `connected`/`netbirdIp` during
  DELETE teardown MUST render Not set up with the Connect form). While
  `setupKeyPending` remains set after connectivity, the bounded poll MUST keep
  refreshing until it clears. Any node with `cleanupFailed` (whether `enabled`
  is true or false) or a disabled node with `setupKeyPending` MUST expose a
  Clear cleanup action that confirms and calls the idempotent DELETE; a
  terminal `cleanupFailed` status MUST stop/avoid polling and MUST NOT render
  the Connecting… state. The Advanced install and configure exposure forms
  MUST use the Easy plain-language labels ("Only at home", "Home + my
  devices", "Anyone on the Internet"), gate Home + my devices on the
  catalog/app `levels` capability, disable it with clear guidance when Remote
  access is not connected, no managed domain exists, or TLS is off, and turn
  TLS off with Private selected MUST fall back to Only at home so no invalid
  Private-without-TLS payload is submitted; the Easy D9 picker MUST keep its
  existing API-level mapping. The wizard step MUST remain skippable and
  resumable. The page and flow MUST be axe-clean in both themes.
  *(tests: `ui/tests/remote-access.spec.ts`, `ui/tests/setup-wizard.spec.ts`,
  `ui/tests/easy-home.spec.ts`)*

### 3.21 File browser (`FR-FILE`) — implemented

This section supersedes roadmap decision **D5** ("file manager: a catalog app").
The file browser, share links and per-dataset search are core for 1.0.0 and
block its release. A0 spike evidence (worker identity with POSIX ACLs,
`openat2`, the immutable flag, SQLite across snapshot/rollback, `sqlite-vec`
speed and node CPU/RAM) is in
[file-browser-rag-spike.md](file-browser-rag-spike.md). Requirements in
§3.21–§3.23 are implemented in A1–A3/B1/C1–C3 (merged on `master` in version
0.9.0) and each lists its executable Rust and mocked Playwright tests below.
The live node drills and the 7-day soak on the final candidate are pending
operator approval; see [1.0.0-candidate.md](1.0.0-candidate.md).

- **FR-FILE-01** — The file broker MUST be a new `naslos-files`
  service (crate `rust/files/`, image `naslos-files`, in `naslos-privileged`)
  on a pod-network Service (never `hostNetwork`). It MUST copy the vmd pattern
  for the bearer token, pinned TLS and CA copy (`vmd-token.yaml`,
  `vmd-tls-secret.yaml`, `rust/api/src/vmd.rs`). The broker MUST run as root
  with the minimum capabilities (including `CAP_LINUX_IMMUTABLE`), a read-only
  root filesystem and `/var/mnt` read-write with `HostToContainer`; its
  ingress MUST be allowed only from the API pod, and it MUST have no Internet
  egress. *(A1 tests: `server::handlers::tests::health_and_ready_are_public`, `server::handlers::tests::every_api_route_requires_the_token`, `server::tests::tls_path_installs_a_process_crypto_provider`, `api::files::tests::quiesce_posts_the_dataset_and_operation_with_the_token`, `scripts/audit.sh` files chart assertions; broker endpoints/tests in `rust/files/`)*
- **FR-FILE-02** — Each user request MUST run in a worker process
  for that identity (one process per identity, never switching identity per
  thread inside the broker). Before touching any user path the worker MUST
  call `setgroups`, `setresgid` and `setresuid` for the user's primary gid/uid
  and supplementary groups, set `no_new_privs`, drop all capabilities
  (including the bounding set while still privileged) and use umask `0007` to
  match Samba. A worker MUST NOT touch a user path until its effective
  uid/gid, supplementary groups, capability sets and `NoNewPrivs` match that
  identity. *(A1 tests: `worker::tests::accepts_the_a0_dropped_identity_status`, `worker::tests::rejects_any_residual_capability_or_wrong_identity`, `worker::tests::identity_drop_sequence_mentions_every_required_call_in_order`)*
- **FR-FILE-03** — Identity MUST be resolved per request from LDAP
  with a cache of at most 60 s using `get_posix_ids`, `get_person().groups`
  and `group_gid()`; the primary-group logic MUST be shared with
  `render_group` so the web and Samba cannot drift. `Person.enabled` MUST be
  required (`get_posix_ids` ignores disabled accounts); uid/gid 0 and uid
  below 10001 MUST be refused; LDAP unavailability MUST fail closed. Admins
  MUST NOT get a permission bypass in the browser: they change ACLs instead.
  The known residual that the first LDAP user can share uid 10001 with the
  app/share service account already applies over SMB and MUST be documented,
  not changed. *(A1 tests: `identity::tests::resolves_primary_group_like_the_samba_render`, `identity::tests::cache_ttl_is_capped_at_sixty_seconds`, `identity::tests::caches_within_ttl_and_refreshes_after_expiry`, `identity::tests::refuses_disabled_accounts_and_bad_ids`, `identity::tests::ldap_failure_fails_closed_even_with_a_stale_cache_entry`, `shares::smbusers::tests::web_and_worker_primary_group_resolution_matches_render_group`)*
- **FR-FILE-04** — Requests MUST carry a dataset GUID and a
  relative path. Resolution MUST be relative to the dataset root with
  `openat2` using
  `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS | RESOLVE_NO_XDEV`.
  An escaping path MUST fail; `NO_XDEV` stops a locked or nested dataset being
  served as an empty folder, and nested datasets MUST be listed as separate
  roots. Symlinks MUST be listed/shown but never followed; absolute paths,
  `.zfs` components and `.naslos` user paths MUST be refused. A `..` component
  that resolves inside the root is harmless to `openat2` but MUST be
  normalised before recording or authorizing so the stored and audited path
  is unambiguous. *(A1 tests: `path::tests::normalizes_dot_segments_and_refuses_escapes`, `path::tests::refuses_absolute_reserved_and_control_paths`, `path::tests::open_beneath_confines_paths_on_linux`, `fsops::tests::path_attacks_are_refused_and_symlinks_are_never_followed`, `fsops::tests::odd_and_non_utf8_names_are_skipped_or_refused_without_panicking`, `fsops::tests::hard_links_are_supported_without_escape`)*
- **FR-FILE-05** — Visible datasets MUST hide the Buddy receive
  dataset, `<pool>/vms`, app storage (`<pool>/apps`), zvols and `.zfs`; a pool
  root MUST be listed only when it is the target of a share. Locked datasets
  MUST be shown as locked; unknown lock state means no access. Non-admins
  MUST see only datasets whose root their worker can open. *(A1 tests: `dataset::tests::hides_reserved_zvol_and_dot_zfs_datasets`, `dataset::tests::pool_root_is_only_listed_when_it_is_a_share_target`, `dataset::tests::locked_is_shown_locked_and_unknown_has_no_access`, `dataset::tests::non_admins_only_see_roots_their_worker_can_open_and_admins_see_flags`, `dataset::tests::nested_datasets_are_separate_roots`, `server::file_api::tests::file_api_maps_guid_proxies_streams_and_audits_upload_events`)*
- **FR-FILE-06** — Each dataset's internal state MUST live in a
  root-owned `.naslos/` folder at the dataset root, holding `index/` (`0700`)
  and `trash/<uid>/` (`0700`, owned by the user). It inherits the dataset's
  encryption and lock state, is created only when the dataset first uses
  trash or indexing, and MUST NOT be a child dataset (lock refuses mounted
  descendants, custom mountpoints are disallowed, and destroy/clone would need
  new rules). The immutable flag MUST be set on `.naslos/` itself so a user
  with write access to the dataset root cannot rename it, while its subfolders
  remain writable; if the flag is unavailable, ownership MUST be verified on
  open and the folder recreated and rebuilt. `.naslos/` MUST be hidden in the
  browser and vetoed in Samba, and the docs MUST state that it appears over
  NFS and is included in snapshots, replication and backups. *(A1 tests: `naslos::tests::creates_index_tree_and_verifies_ownership`, `naslos::tests::creates_trash_subdir_owned_by_the_user`, `naslos::tests::rejects_symlink_naslos_and_refuses_uid_zero_trash`, `shares::render::tests::every_samba_share_vetoes_the_naslos_state_directory`, `fsops::tests::mkdir_rename_move_copy_and_delete_behavior`, `fsops::tests::trash_purge_removes_only_items_older_than_thirty_days`; NFS visibility and snapshot/backup inclusion documented in `docs/files.md`)*
- **FR-FILE-07** — Quiesce hook: before lock, unmount, rollback,
  destroy, promote or pool export, the API MUST tell the broker to stop jobs,
  end workers and close files for that dataset. Rollback and other maintenance
  MUST NOT proceed while a worker holds index files open (the A0 spike showed
  `zfs rollback` succeeding with an open SQLite handle and leaving old and new
  readers on different data); `.part` cleanup and any deferred rebuild MUST
  run after unlock. *(A1 tests: `server::handlers::tests::quiesce_and_resume_track_state`, `api::files::tests::quiesce_posts_the_dataset_and_operation_with_the_token`, `worker::tests::job_tracker_stops_dataset_jobs`, `server::files::tests::unreachable_broker_fails_closed_with_503`, `server::files::tests::broker_quiesce_is_called_before_the_operation`, `server::file_handlers::tests::quiesce_mid_upload_fails_clear_and_cleans_part_after_resume`, `server::file_handlers::tests::cross_dataset_copy_is_a_job_and_quiesce_cancels_it`; hooks wired in `rust/api/src/server/zfs.rs`)*
- **FR-FILE-08** — Routes under `/api/files/*` MUST cover roots,
  paged list, stat, download, preview, mkdir, rename, move, copy, delete,
  trash (list, restore, empty), upload sessions and jobs. Each MUST be declared
  in `rbac.rs` at the signed-in baseline tier, and MCP tokens (which have no
  POSIX identity) MUST be refused. *(A2 tests: `rbac::tests::file_routes_are_baseline_and_actions_are_stable`, `server::file_api::tests::mcp_tokens_are_refused_on_file_routes`, `server::file_api::tests::file_api_maps_guid_proxies_streams_and_audits_upload_events`, `server::file_handlers::tests::file_routes_round_trip_upload_list_delete_restore_and_empty`, route inventory in `rust/api/src/server/mod.rs`)*
- **FR-FILE-09** — Downloads MUST stream with `Range`, `ETag` and
  backpressure. Folder downloads MUST stream a ZIP64 archive with no staging
  on disk; unreadable entries MUST be skipped and listed in a manifest inside
  the zip. *(A2 tests: `fsops::tests::zip_manifest_lists_skipped_entries_and_is_zip64`, `server::file_handlers::tests::download_range_etag_preview_safety_and_zip_manifest`)*
- **FR-FILE-10** — Uploads MUST be resumable sessions: begin, 8 MiB
  chunks at an explicit offset, commit and cancel. A session MUST survive a
  page reload. The broker MUST write a hidden `.part` file **in the destination
  folder** as the user so setgid, default ACLs and quotas apply; commit MUST
  fsync and rename without replacing, and overwrite needs explicit
  confirmation. Stale parts MUST be removed after 24 h. A failed or full
  upload MUST remove the partial data and leave any original untouched. *(A2 tests: `fsops::tests::uploads_create_hidden_part_resume_write_commit_and_overwrite`, `server::file_handlers::tests::file_routes_round_trip_upload_list_delete_restore_and_empty`, `tests/permissions.rs::new_file_and_directory_inherit_owner_group_mode_and_default_acl`, `tests/permissions.rs::permission_denied_blocks_write_and_read_without_bypassing_posix`)*
- **FR-FILE-11** — The existing tight binary body exemption at the
  auth content-type guard (`rust/api/src/auth.rs:275`, currently
  `/api/virt/images/upload` for FR-VMT) MUST remain; the same single-route
  exemption MUST be extended to the FR-FILE upload chunk route, and no other
  route added. Audit MUST record upload begin, commit and cancel, not each
  chunk; every other file mutation MUST be audited, and an unavailable audit
  log MUST refuse mutations (fail closed). *(A2 tests: `auth::tests::files_upload_chunk_is_the_only_extra_binary_body_exemption`, `server::file_api::tests::file_api_maps_guid_proxies_streams_and_audits_upload_events`, `server::file_api::tests::degraded_audit_refuses_file_mutations_fail_closed`)*
- **FR-FILE-12** — Moves and copies: same-dataset moves MUST be a
  rename. Cross-dataset moves MUST be cancellable jobs that delete the source
  only after a verified copy; cross-dataset copies MUST also be cancellable
  jobs and MUST NOT modify the source. *(A2 tests: `fsops::tests::cross_dataset_copy_verifies_and_move_deletes_only_after_copy`, `server::file_handlers::tests::cross_dataset_copy_is_a_job_and_quiesce_cancels_it`, `jobs::tests::jobs_are_owner_scoped_and_cancellable`, `jobs::tests::quiesce_cancels_jobs_touching_the_dataset`, `jobs::tests::finish_records_progress_and_failure`)*
- **FR-FILE-13** — Trash MUST rename the entry into
  `trash/<uid>/` with its original path recorded; if a rename to trash is not
  permitted the operation MUST return the error and NEVER fall back to
  permanent deletion. A daily purge MUST remove items older than 30 days. *(A2 tests: `fsops::tests::mkdir_rename_move_copy_and_delete_behavior`, `fsops::tests::trash_failure_returns_error_never_permanent_delete`, `fsops::tests::trash_purge_removes_only_items_older_than_thirty_days`, `server::file_handlers::tests::file_routes_round_trip_upload_list_delete_restore_and_empty`)*
- **FR-FILE-14** — Preview safety: user files share the admin UI's
  origin. Inline serving MUST be allowed only for raster images, audio, video,
  PDF and text served as `text/plain`; HTML and SVG MUST always download. File
  responses MUST carry `nosniff` and a sandboxing CSP. *(A2 tests: `fsops::tests::preview_classification_never_inlines_html_or_svg`, `server::file_handlers::tests::download_range_etag_preview_safety_and_zip_manifest`)*
- **FR-FILE-15** — The UI MUST provide `/files` in both Easy and Advanced
  modes with breadcrumbs, table/grid views, multi-select, drag-and-drop, an
  upload queue, preview, trash and "My links", with keyboard and mobile
  support. Datasets, Folders and Shares MUST link to it. The non-admin sidebar
  MUST show only Dashboard, Files, Search and Account. *(Mocked Playwright:
  `ui/tests/files.spec.ts`; the API client is isolated in
  `ui/src/lib/files/api.ts` against the implemented `/api/files/*` and
  `/api/share-links/*` contract in [api.md](api.md).)*
- **FR-FILE-16** — The extractor MUST be a sidecar from the same
  image with no data mounts, dropped capabilities and CPU, memory, time and
  output limits. The broker MUST pass file bytes over a Unix socket; hostile
  documents MUST NEVER be parsed as root. *(C2 tests: `extract::tests::unix_socket_roundtrip_and_limits`, `extract::tests::size_pixels_ratio_pages_and_time_guards_return_reasons`, `scripts/audit.sh` rendered extractor-sidecar assertions: same image, no data mounts, non-root, dropped ALL caps, CPU/memory limits, socket-only shared volume; `files/Dockerfile` pinned tooling check)*
- **FR-FILE-17** — Failure semantics: when `naslos-files` is down,
  files, links and search MUST show unavailable while SMB/NFS and the rest of
  the UI are unaffected; when LDAP is down, file access MUST be refused; when
  audit is unavailable, mutations (including link creation) MUST be refused;
  a dataset locked mid-transfer MUST end the transfer with a clear error and
  run `.part` cleanup after unlock; a full pool or quota MUST fail the upload,
  remove partial data and leave the original untouched. *(A2 tests: `server::file_handlers::tests::quiesce_mid_upload_fails_clear_and_cleans_part_after_resume`, `server::file_api::tests::broker_outage_is_a_clear_503_for_files_only`, `server::file_api::tests::degraded_audit_refuses_file_mutations_fail_closed`, `tests/permissions.rs::permission_denied_blocks_write_and_read_without_bypassing_posix`)*
- **FR-FILE-18** — Upgrades and rollback: upgrades MUST add no Helm
  keys to the eight preserved installer keys; all toggles live in node
  settings. The browser is on after upgrade; share links, public reach and
  indexing are off until an admin enables them. `.naslos/` is created only
  when a dataset first uses trash or indexing. Rolling back leaves user files
  untouched, old builds ignore `.naslos/` and `share-links.json`, and the
  bumped `node_settings` schema MUST be confirmed readable by the N-1 build
  (or the rollback step documented). For the schema-v8 share-link section
  (and schema-v9 `ai.datasets` indexing section) the rollback step is
  documented in `docs/operations.md` / `docs/deployment.md` (restore the
  pre-migrate `node-settings.json` backup, or remove `shareLinks` / `ai.datasets`
  and set `version: 7` / `version: 8` before starting an N-1 build);
  `share-links.json` is ignored by older builds and links default off;
  `.naslos/index/` is ignored and rebuilt from files. *(C2 tests:
  `node_settings::tests::v8_document_migrates_to_v9_with_empty_datasets_and_rollback_backup`,
  `node_settings::tests::a_v9_document_roundtrips_dataset_indexing_settings_without_keys`,
  `node_settings::tests::a_newer_document_fails_closed_and_is_never_overwritten`;
  live N-1→N upgrade/rollback drill pending in
  [1.0.0-candidate.md](1.0.0-candidate.md))*

### 3.22 Share links (`FR-LINK`) — implemented

Share links are download-only links to a file or a folder zip; anonymous upload
is out of scope. Public reach is an admin opt-in on a managed domain; otherwise
reach is LAN and NetBird only.

- **FR-LINK-01** — Share links MUST be served by an isolated second
  `naslos-api` listener on `:8081` whose router mounts only `/s/*`; admin and
  `/api` routes MUST NOT exist on it, and no Authelia bypass MAY be added to
  the `/api` rules. Pages MUST be small server-rendered HTML with no SPA.
  *(B1 tests: `tests/share_links.rs::share_router_mounts_only_s_routes_without_api_or_auth`, `server::share_links::tests::audit_unavailable_refuses_link_creation_fail_closed`, `server::share_links::tests::public_share_domain_selection_requires_public_app_records`, `server::share_links::tests::share_public_dns_cleanup_is_scoped_to_the_changed_domain`, and the chart assertions in `scripts/audit.sh`)*
- **FR-LINK-02** — On LAN and NetBird, `https://<naslos host>/s/<token>`
  MUST route to `:8081` with an `ipAllowList` of LAN and NetBird CIDRs. Public
  reach MUST be an admin opt-in: `https://share.<domain>/s/<token>` MUST be
  rendered at runtime like `nas.<domain>` in the apps namespace, use the
  domain's wildcard TLS Secret, strip client identity headers and add security
  headers. Its DNS MUST follow public app records with the ownership and
  conflict rules of FR-DNS-09. *(B1 tests:
  `routing::tests::public_share_route_is_isolated_with_security_headers_and_no_auth`,
  `dnsrecords::private_exposure_tests::public_share_cname_follows_public_app_records_with_fr_dns_09_rules`,
  `server::share_links::tests::public_share_domain_selection_requires_public_app_records`,
  `tests/share_links.rs::share_settings_validation_limits_expiry_and_public_reach`,
  chart assertions in `scripts/audit.sh`)*
- **FR-LINK-03** — The `share` host label MUST be reserved:
  `validate_subdomain` MUST block new uses, the host-claim check MUST include
  it, and enabling public links MUST be refused if an installed app already
  uses it. *(B1 tests: `apps::tests::subdomain_validation`,
  `apps::tests::share_host_label_is_reserved_in_host_claims_and_detected_on_records`,
  `tests/share_links.rs::share_settings_validation_limits_expiry_and_public_reach`)*
- **FR-LINK-04** — Tokens MUST be 256 random bits stored only as
  their SHA-256 hash. The link URL MUST be shown once; a lost link is replaced
  by creating a new one. Links MUST expire after 7 days by default, with an
  admin-configurable maximum defaulting to 90 days; a password (Argon2id,
  optional, submitted by POST into a cookie scoped to that link) and a download
  limit are optional. *(B1 tests:
  `share_links::tests::token_is_256_bits_and_store_never_keeps_plaintext`,
  `share_links::tests::tokens_are_unique_and_valid_shape`,
  `share_links::tests::password_hashes_use_argon2id`,
  `share_links::tests::expiry_defaults_to_seven_and_honours_maximum`,
  `tests/share_links.rs::password_post_sets_scoped_cookie_and_wrong_passwords_back_off`,
  `tests/share_links.rs::management_create_list_revoke_audits_and_never_reveals_tokens`)*
- **FR-LINK-05** — Every access MUST re-resolve the creator and open
  the path as that user. The link MUST be bound to the dataset GUID, path and
  inode so a replaced file is not exposed. A disabled creator, lost permission,
  locked dataset, expiry, revocation or replacement MUST all return the same
  generic 404. *(B1 tests:
  `tests/share_links.rs::generic_404_for_every_access_failure`,
  `share_links::tests::expiry_is_fail_closed_and_limits_count_atomically`,
  `fsops::tests::expected_inode_binding_refuses_a_replaced_file_and_folder`)*
- **FR-LINK-06** — Share-link access MUST apply per-IP and per-link
  rate limits, password backoff and a global concurrent-download cap; responses
  MUST be `no-store`, `Referrer-Policy: no-referrer` and `noindex`. Tokens MUST
  be redacted from access logs and audit records. *(B1 tests:
  `tests/share_links.rs::rate_limits_per_ip_and_global_concurrent_download_cap`,
  `tests/share_links.rs::password_post_sets_scoped_cookie_and_wrong_passwords_back_off`,
  `tests/share_links.rs::generic_404_for_every_access_failure`,
  `share_links::tests::rate_limiter_and_password_backoff_bite`,
  `tests/share_links.rs::management_create_list_revoke_audits_and_never_reveals_tokens`)*
- **FR-LINK-07** — A download MUST count when its first byte is
  served; `Range` continuations in the same session MUST NOT count again.
  *(B1 test:
  `tests/share_links.rs::download_counts_on_first_byte_and_range_continuations_do_not_recount`)*
- **FR-LINK-08** — Users MUST be able to list and revoke their own
  links; admins MUST see and revoke all links; turning the feature off MUST
  disable every link at once. Link creation and revocation MUST be audited,
  and link creation MUST be refused when audit is unavailable. The browser MUST
  expose "My links" and admin/public-reach controls. *(B1 tests:
  `tests/share_links.rs::management_create_list_revoke_audits_and_never_reveals_tokens`,
  `tests/share_links.rs::turning_the_feature_off_disables_every_link_at_once`,
  `server::share_links::tests::audit_unavailable_refuses_link_creation_fail_closed`,
  `rbac::tests::share_link_routes_are_baseline_and_actions_are_stable`,
  mocked/Playwright coverage in `ui/tests/files.spec.ts` for My links and the
  admin controls)*
- **FR-LINK-09** — Links MUST be stored in `share-links.json` on the
  state volume, written atomically at mode `0600`, using the existing
  corrupt-store policy. *(B1 tests:
  `share_links::tests::corrupt_store_refuses_mutations_and_is_backed_up`,
  `share_links::tests::atomic_save_leaves_no_temp_files_and_preserves_public_dns`)*

### 3.23 Search and cited answers (`FR-RAG`) — implemented

Per-dataset search and optional cited answers are implemented across the
broker, the extractor, the API and an admin UI; the operator supplies cloud
models or an own OpenAI-compatible server (Ollama or compatible). Out of scope
for 1.0: model runtime or GPU on the NAS, anonymous uploads, chat history,
user-supplied API keys, audio/video transcription, in-browser editing, file
access through MCP, and browsing ZFS snapshots.

- **FR-RAG-01** — Model connections MUST use one OpenAI-compatible
  client for `/embeddings` and `/chat/completions`, with presets for OpenAI,
  Mistral, Gemini, OpenRouter, Ollama and Custom; each preset's current API
  MUST be verified before shipping. A provider without embeddings MAY be used
  only for answers.
  *(C1 tests: `ai::tests::presets_encode_verified_urls_models_and_dimensions`,
  `ai::tests::validation_allows_answer_only_and_embedding_only_and_rejects_garbage`,
  `ai::tests::a_provider_without_embeddings_is_answers_only`,
  `ai::tests::private_opt_in_is_only_for_own_server_presets`,
  `ai::client::tests::openai_compatible_request_shapes`,
  `ai::client::tests::embeddings_response_orders_and_validates_vectors`,
  `ui/tests/ai-settings.spec.ts`; presets verified 2026-12-31 in
  `docs/search.md`.)*
- **FR-RAG-02** — Model connection metadata MUST live in a new `ai`
  section of `node_settings` (schema bumped); keys MUST live in Kubernetes
  Secrets in `naslos-keys` and MUST NEVER be returned, logged or exported.
  *(C1 tests: `node_settings::tests::ai_section_migrates_from_v7_roundtrips_without_keys_and_preserves_rollback_backup`,
  `server::ai::tests::api_key_is_written_to_a_secret_and_never_returned_or_exported`,
  `node_settings::tests::a_v9_document_roundtrips_dataset_indexing_settings_without_keys`,
  `server::config_export::tests::secret_material_is_never_exported` and the
  config-import API-owned skip assertions.)*
- **FR-RAG-03** — Provider URLs MUST reuse the connect-time pinned
  resolver from `cloud/net.rs`: cloud endpoints MUST use HTTPS on 443 to
  public addresses only; an own server MUST require an explicit "private
  network" opt-in limited to `nodeCIDR` or a Service in a Naslos app namespace
  (HTTP allowed there with a warning); loopback, metadata, the node IP and
  other cluster addresses MUST always be blocked. The chart MUST render a
  `naslos-api-ai-egress` TCP 443 policy by default; the LAN remains reachable
  through `nodeCIDR` across web upgrades, and no Helm toggle MAY be added for
  it.
  *(C1 tests: `ai::egress::tests::cloud_requires_https_443_and_public_addresses`,
  `ai::egress::tests::loopback_metadata_node_ip_and_cluster_are_blocked_even_with_opt_in`,
  `ai::egress::tests::private_opt_in_is_limited_to_node_cidr_or_app_service`,
  `ai::egress::tests::private_http_is_accepted_with_a_warning_and_service_shapes_parse`,
  `ai::egress::tests::redirects_are_revalidated_and_cannot_downgrade_or_reach_blocked_targets`,
  and `scripts/audit.sh` `check_security_rendering` chart assertions for
  `naslos-api-ai-egress` and the `AI_*` resolver env.)*
- **FR-RAG-04** — "Test connection" MUST check the embedding
  dimension and, when configured, a short answer.
  *(C1 tests: `ai::tests::test_connection_reports_embedding_and_answer_success`,
  `ai::tests::test_connection_maps_dimension_mismatch_and_auth_failure`,
  `ai::tests::test_connection_maps_blocked_targets`, and
  `ui/tests/ai-settings.spec.ts` success/dimension-mismatch UI coverage.)*
- **FR-RAG-05** — Each dataset's indexing MUST be admin-controlled:
  enable, embedding connection/model, optional answer connection/model, OCR
  languages, excluded folders, maximum file size and optional monthly token
  cap. Users MUST see a Cloud/Local badge for the dataset. Read-only datasets
  MUST be refused. *(C2 tests: `server::rag::tests::admin_settings_dry_scan_consent_read_only_disabled_and_delete_flow`, `node_settings::tests::dataset_index_settings_are_normalized_validated_and_persisted_with_consent`, `rag::tests::consent_matches_provider_and_dataset_and_rejects_provider_change`, `ui/tests/ai-indexing.spec.ts`, `ui/tests/files.spec.ts` badge; API/UI routes `server::rag`, `ui/src/routes/settings/ai/+page.svelte`)*
- **FR-RAG-06** — Before enabling, a dry scan MUST show file count,
  size and estimated tokens (never a price). Cloud consent MUST name the
  provider and dataset and be recorded in the audit log; changing to a
  different provider MUST ask again; encrypted datasets MUST get an extra
  warning that text leaves the encrypted boundary. Disabling MUST offer to
  delete the index. *(C2 tests: `server::rag::tests::admin_settings_dry_scan_consent_read_only_disabled_and_delete_flow`, `rag::tests::encrypted_dataset_detection_and_warning_text`, `ui/tests/ai-indexing.spec.ts` dry scan/consent/encrypted/disable-delete; C3 tests: `server::search::tests::cloud_embedding_and_answer_require_matching_consent`, `server::search::tests::cloud_embedding_consent_does_not_cover_a_different_cloud_answer_provider`, `server::rag::tests::answer_provider_consent_is_recorded_independently_of_embedding_consent`)*
- **FR-RAG-07** — The index MUST be one SQLite file per dataset with
  FTS5 and `sqlite-vec` pinned to stable `0.1.9` (not the alpha `0.1.10`),
  behind a `VectorStore` trait, and MUST always be rebuildable from the files.
  *(C2 tests: `index::store::tests::sqlite_vec_is_pinned_to_stable_0_1_9_and_fts5_works`, `index::store::tests::signature_dimension_mismatch_is_refused_and_clear_resets`, `index::scan::tests::corrupt_index_is_moved_aside_and_rebuilt_and_quiesce_closes_handles`, `scripts/audit.sh` `check_files_extractor_tooling`)*
- **FR-RAG-08** — The pipeline MUST be: broker scans and stores;
  extractor produces text; API requests embeddings and returns vectors. API
  keys MUST NEVER reach the root pod. *(C2 tests: `extract::tests::unix_socket_roundtrip_and_limits`, `server::rag::tests::pipeline_embeds_with_api_key_never_sent_to_broker_and_resumes_after_failure`, `scripts/audit.sh` extractor-sidecar chart assertions)*
- **FR-RAG-09** — Change detection MUST use inode, size, mtime and
  ctime, then a content hash to skip re-embedding; deleted files MUST be
  removed from the index. *(C2 tests: `index::scan::tests::change_detection_hashes_skips_reembedding_and_removes_deleted`)*
- **FR-RAG-10** — Indexed formats MUST include text, Markdown, code,
  CSV, HTML, PDF, DOCX/XLSX/PPTX, ODT/ODS/ODP and EPUB. Tesseract MUST be used
  for images and for PDF pages with no text layer. All other files are
  searchable by name only. *(C2 tests: `extract::tests::text_html_csv_and_code_extract_under_output_limit`, `extract::tests::office_odf_and_epub_documents_extract_text`, `extract::tests::pdf_text_layer_and_ocr_fallback_use_languages`)*
- **FR-RAG-11** — OCR languages shipped MUST be English, Ukrainian,
  French, German, Spanish, Italian, Portuguese, Polish and Dutch; an admin
  picks them per dataset with English as the default. *(C2 tests: `extract::tests::pdf_text_layer_and_ocr_fallback_use_languages`, `node_settings::tests::dataset_index_settings_are_normalized_validated_and_persisted_with_consent`, `files/Dockerfile` pinned language-pack check in `scripts/audit.sh`; `ui/tests/ai-indexing.spec.ts` OCR language selection)*
- **FR-RAG-12** — Extraction MUST enforce limits on size, pages,
  pixels, decompression ratio and time. One bad file MUST be recorded with a
  reason and MUST NEVER stop the job; parsing runs in the unprivileged
  extractor (FR-FILE-16), never as root. *(C2 tests: `extract::tests::size_pixels_ratio_pages_and_time_guards_return_reasons`, `extract::tests::corrupt_documents_fail_with_a_reason_and_name_only_is_no_text`, `index::scan::tests::one_bad_file_is_recorded_and_does_not_stop_the_job`)*
- **FR-RAG-13** — Indexing load control: one dataset at a time, low
  CPU/IO priority, bounded batches, provider backoff, paused during scrub or
  resilver, resumable after restart, stopped when pool free space is low or
  the token cap is reached. Indexing covers one dataset, never its child
  datasets. Rescan is hourly by default and immediate for changes made in the
  browser. *(C2 tests: `rag::tests::load_control_pauses_for_scrub_resilver_and_low_free_space`, `rag::tests::browser_change_marks_dirty_and_notifies`, `server::rag::tests::load_control_pauses_during_scrub_without_embedding`, `server::rag::tests::token_cap_stops_embeddings_and_cap_chunk_status_pauses`, `index::scan::tests::read_only_dataset_is_refused_by_dry_scan_and_sync`, `files` `EXTRACTOR_*`/`RAG_*` env vars)*
- **FR-RAG-14** — Vector search is a linear scan, so each dataset
  MUST have a chunk cap derived from the A0 benchmark:
  `max_chunks = min(100_000, floor(38_400_000 / embedding_dimension))`
  (100,000 chunks at 384 dims, 50,000 at 768, 25,000 at 1536 — about 146 MiB
  of float32 vectors, ~157–166 MiB SQLite on disk including WAL, and
  ~275 ms p95 for a k=10 query on the 4 vCPU / 8 GiB scratch VM). At the cap,
  name and keyword search MUST stay available and the UI MUST show a warning.
  *(C2 tests: `index::tests::chunk_cap_matches_the_a0_benchmark_formula`, `index::scan::tests::chunk_cap_stops_embeddings_but_keeps_names_searchable`, `ui/tests/ai-indexing.spec.ts` chunk-cap warning)*
- **FR-RAG-15** — Changing the embedding model MUST build a new
  index alongside the old one and then swap. If the provider is down, search
  MUST fall back to keywords and say so. *(C2 tests: `index::scan::tests::model_change_builds_alongside_then_swaps`, `server::rag::tests::model_change_builds_alongside_and_swaps`, `index::scan::tests::corrupt_index_is_moved_aside_and_rebuilt_and_quiesce_closes_handles`; C3 tests: `index::scan::rrf_tests::raw_search_uses_rrf_and_falls_back_to_keyword_on_dimension_mismatch`, `server::search::tests::search_embeds_query_falls_back_to_keywords_when_provider_is_down`, `server::search::tests::search_reports_disabled_missing_corrupt_cap_and_model_mismatch`, `ui/tests/search.spec.ts` fallback notices)*
- **FR-RAG-16** — `POST /api/search` MUST search one dataset or all
  datasets the user can read, merging keyword and vector results with
  reciprocal rank fusion per dataset (vectors from different models are not
  comparable).
  *(C3 tests: `index::scan::rrf_tests::reciprocal_rank_fusion_merges_per_dataset_and_marks_hybrid`, `server::search::tests::search_all_readable_scope_interleaves_datasets_and_skips_locked`, `server::search::tests::all_readable_search_embeds_the_query_once_per_model`, `server::search::tests::explicit_dataset_requires_a_readable_root_for_search_and_ask`, `server::search::tests::search_embeds_query_falls_back_to_keywords_when_provider_is_down`, `ui/tests/search.spec.ts`)*
- **FR-RAG-17** — Permission check: the index is built as root, so
  every hit MUST be opened by the **user's worker** before its name, passage
  or count is returned. The search MUST fetch more candidates until the page
  is full and MUST NEVER reveal a hidden-hit count. A repeat after an ACL
  change without re-indexing MUST obey the live check.
  *(C3 tests: `server::index_handlers::tests::search_hides_acl_denied_hits_and_fills_the_page_from_more_candidates`, `server::index_handlers::tests::search_refuses_disabled_users_without_results`, `server::index_handlers::tests::group_change_takes_effect_without_reindexing`, `server::index_handlers::tests::symlinks_nested_paths_and_odd_names_are_confined`, `server::index_handlers::tests::search_pages_permitted_hits_without_leaking_hidden_counts`, `server::index_handlers::tests::search_dedupes_chunks_before_limiting_and_still_fills_the_page`, `server::index_handlers::tests::search_rejects_paging_beyond_aligned_limits`, `server::search::tests::explicit_dataset_requires_a_readable_root_for_search_and_ask`, `ui/tests/search.spec.ts` non-admin scope)*
- **FR-RAG-18** — `POST /api/search/ask` MUST stream an answer for
  **one** dataset; only passages that passed the permission check MAY be sent
  to the model. Citations MUST link to the file. Prior turns live in the
  browser only (no saved chat history). If the passages do not support an
  answer, the answer MUST say so. Ask MUST be unavailable when no answer model
  is configured.
  *(C3 tests: `server::search::tests::ask_streams_cited_answer_with_untrusted_passages_and_metadata_audit`, `server::search::tests::ask_requires_an_answer_model_and_validates_limits`, `server::search::tests::ask_handles_provider_errors_without_leaking_details_and_says_when_no_passages`, `server::search::tests::ask_clamps_long_question_for_retrieval_but_keeps_it_for_the_model`, `server::search::tests::all_readable_search_embeds_the_query_once_per_model`, `server::search::tests::cloud_embedding_and_answer_require_matching_consent`, `ai::client::tests::chat_stream_delivers_sse_deltas_and_accepts_json_fallback`, `ai::client::tests::chat_stream_stops_when_the_receiver_cancels`, `ai::client::tests::chat_stream_times_out_waiting_for_headers`, `ai::egress::tests::streaming_client_builds_without_a_total_timeout`, `ui/tests/search.spec.ts` streamed answer/history/citations/disabled Ask/long-history clamp/selector disabled while streaming)*
- **FR-RAG-19** — Prompt injection: passages are untrusted and the
  model has no tools. Rendered passages MUST be sanitised text with no images
  or external links (the UI's CSP allows remote images and could leak data);
  links MUST come only from Naslos-built citations.
  *(C3 tests: `search::tests::prompt_treats_passages_as_untrusted_data_without_tools`, `ai::client::tests::chat_messages_body_has_roles_stream_flag_and_no_tools`, `server::search::tests::ask_streams_cited_answer_with_untrusted_passages_and_metadata_audit`, `ui/tests/search.spec.ts` injection/HTML escaping and no external image/links)*
- **FR-RAG-20** — Search and Ask MUST apply per-user rate limits and
  audit that a question was asked, the dataset and the provider, but NOT the
  question or answer text.
  *(C3 tests: `search::tests::rate_limit_is_per_user_and_bucket`, `server::search::tests::search_validation_rate_limit_and_mcp_refusal`, `server::search::tests::ask_has_its_own_per_user_rate_limit`, `server::search::tests::ask_streams_cited_answer_with_untrusted_passages_and_metadata_audit` audit metadata/no text + request correlation)*
- **FR-RAG-21** — Failure semantics: a corrupt index MUST be moved
  aside and rebuilt, with keyword/semantic search unavailable meanwhile; a
  provider error or bad key MUST pause indexing with a reason and an alert
  while keyword search continues; a provider outage during search MUST fall
  back to keywords and say so. *(C2 tests: `index::scan::tests::corrupt_index_is_moved_aside_and_rebuilt_and_quiesce_closes_handles`, `server::rag::tests::pipeline_embeds_with_api_key_never_sent_to_broker_and_resumes_after_failure`, `extract::tests::corrupt_documents_fail_with_a_reason_and_name_only_is_no_text`; C3 tests: `server::search::tests::search_embeds_query_falls_back_to_keywords_when_provider_is_down`, `server::search::tests::search_reports_disabled_missing_corrupt_cap_and_model_mismatch`, `server::search::tests::broker_rebuild_and_corrupt_fallbacks_are_classified_before_semantic_unavailable`, `server::search::tests::ask_handles_provider_errors_without_leaking_details_and_says_when_no_passages`)*

## 4. API contracts (normative)

### 4.1 Conventions

- **API-01** — All `naslos-api` routes live under `/api/`; agent routes under
  `/api/v1/`. The isolated share-link listener on `:8081` serves only `/s/*`
  under the SEC-21 exception.
- **API-02** — Errors MUST use `{"error": "<message>"}` with a proper HTTP
  status (400 invalid input, 404 unknown, 405 wrong method, 503 dependency
  unavailable). Unknown `/api/*` paths remain behind the auth gate. *(contract
  tests: `unknown_routes_return_json_404`, `a_wrong_method_returns_json_405`)*
- **API-03** — Wrong HTTP method MUST yield `405`.
- **API-04** — List responses MUST be JSON arrays, never `null` (see
  FR-IDN-08).

### 4.2 `naslos-api` routes

| Route | Methods | Notes |
| --- | --- | --- |
| `/api/health` | GET | Liveness (process only, never LDAP-dependent) |
| `/api/ready` | GET | Readiness; always 200, reports `{"status","ldap":"up"\|"down"}` |
| `/api/auth/me` | GET | Authenticated user from trusted headers |
| `/api/users` | GET, POST | List (array) / create |
| `/api/users/{uid}` | GET, PUT, DELETE | Detail / update fields and group membership / delete |
| `/api/users/{uid}/password` | POST | Change password (updates Samba hash too) |
| `/api/users/{uid}/enable` `/disable` | POST | `shadowExpire` toggling |
| `/api/account/password` | PUT | Caller changes only their own password (uid from `Remote-User`; current password verified; FR-IDN-19/20) |
| `/api/groups` | GET, POST | List (array) / create (description optional) |
| `/api/groups/{cn}` | GET, PUT, DELETE | Detail / update members / delete |
| `/api/catalog` | GET | Available apps |
| `/api/catalog/{app}` | GET | App detail + JSON-Schema form |
| `/api/apps` | GET | Installed apps |
| `/api/apps/{app}` | GET, PUT, DELETE | Detail / configure / uninstall |
| `/api/providers` | GET | Declarative DNS providers + override load errors (§3.9) |
| `/api/ddns` | GET, POST | Dynamic-DNS entries (credentials never returned) / create (§3.9) |
| `/api/ddns/{id}` | GET, PUT, DELETE | Entry detail / update / delete (deletes its credential Secret) |
| `/api/ddns/{id}/run` | POST | Force one reconcile even when the IP is unchanged |
| `/api/system/version` | GET | Running Naslos/chart/Talos/Kubernetes, release pins, profile, `upgradable` (§3.11) |
| `/api/system/settings` | GET, PUT | API-owned node settings (D1): Buddy receive enable/dataset; admin-only, audited, survives a web upgrade (FR-BUD-22/23, FR-CFG-07) |
| `/api/system/config/export` | GET | Versioned, secret-free declarative config download (`Content-Disposition`; FR-CFG) |
| `/api/system/config/import` | POST | Strict import of the export envelope for shares, schedules, domains, DDNS entries and dataset registry records (`?apply=true&confirm=apply` commits; FR-CFG-04) |
| `/api/system/updates` | GET | Cached update check, candidate, stepping decision |
| `/api/system/updates/check` | POST | Run an update check now |
| `/api/system/operations` | POST | Start an ordered upgrade operation (`202`; `409` lock; `412` precondition) |
| `/api/system/operations/current` | GET | Operation status + Job log tail |
| `/api/disks` | GET | Node disks |
| `/api/disks/health` | GET | Per-disk SMART + ZFS health (FR-DHK) |
| `/api/disks/recommend` | POST | Topology advisor |
| `/api/setup/plan` | POST | Read-only storage planner: disk groups, `most-space`/`balanced`/`most-protection` plans with usable bytes and tolerated failures, unassigned reasons, warnings, importable pools + contents, per-plan consent tokens (FR-SETUP-01) |
| `/api/setup/apply` | POST | Consent-bound background apply job (`202`; `400`/`409`; admin-only, audited; reuses pool create/import guards; erase consent by serial; start-fresh typed confirmation; optional SMART short-test precheck) (FR-SETUP-02...06) |
| `/api/setup/jobs` | GET | Setup apply jobs: running plus newest 20 finished (FR-SETUP-02/07) |
| `/api/setup/jobs/{id}` | GET | Setup job detail with ordered steps and progress (`404` unknown) (FR-SETUP-02/07) |
| `/api/volumes/zfs` | GET | Pools (live via agent) |
| `/api/volumes/zfs/import` | POST | Import existing pool |
| `/api/volumes/zfs/{pool}` | GET, DELETE | Pool health / destroy |
| `/api/volumes/zfs/{pool}/raidz/expand` | POST | Attach one disk to a RAIDZ vdev (`?confirm=<disk>` in the body; `409` while a scrub/resilver/expansion runs) (FR-STO-12) |
| `/api/volumes/zfs/{pool}/spares` | POST, DELETE | Add / remove (`?disk=`) a hot spare (FR-STO-13) |
| `/api/volumes/zfs/{pool}/cache` | POST, DELETE | Add / remove (`?disk=`) an L2ARC read cache vdev |
| `/api/volumes/zfs/arc` | GET, PUT | Read ZFS ARC stats and configured limit / update runtime `zfs_arc_max` (`{maxBytes}`) |
| `/api/volumes/zfs/{pool}/spare-autoreplace` | GET, PUT | Read / set (`{enabled}`) the per-pool hot-spare auto-activation opt-in (`naslos:spare-autoreplace`); new pools default on, existing pools read off (FR-STO-13) |
| `/api/volumes/zfs/{pool}/special` | POST | Add a mirrored special vdev (two disks; typed confirm on RAIDZ2/3) (FR-STO-14) |
| `/api/volumes/zfs/{pool}/log` | POST, DELETE | Add (`{disk}`) / remove (`?disk=`) a separate log (SLOG/ZIL) vdev; one logs group, `409` during a RAIDZ expansion (FR-STO-15) |
| `/api/volumes/zfs/{pool}/scrub` | POST | Start a scrub now (`202`; `409` when a scrub/resilver is running) (FR-STO-11) |
| `/api/storage/schedules` | GET, POST, DELETE | Snapshot and scrub schedules: list / create-or-update / delete (`?id=`) (FR-STO-10/11) |
| `/api/datasets/quotas?dataset=` | GET, PUT, DELETE | Per-user/per-group quotas by directory name or numeric id (FR-QUO): list usage/quotas, set `{dataset,kind,name\|id,size}`, clear (`?dataset=&kind=&name=\|id=`) |
| `/api/replication/send` | POST | Local ZFS replication `{source, destination, snapshot?, recursive?, pruneKeep?}` → `202 {"jobId"}` (FR-REP) |
| `/api/replication/jobs` | GET | Local replication jobs (running + recent finished) (FR-REP-01/06) |
| `/api/replication/jobs/{id}` | GET, DELETE | Job detail incl. progress / cancel a running job (FR-REP-01/06) |
| `/api/cloud/destinations` | GET, POST | Cloud destinations (credentials never returned) / create (FR-REP-11) |
| `/api/cloud/destinations/{id}` | GET, PUT, DELETE | Destination detail / update (blank credentials keep) / delete (`409` when a job or schedule uses it) |
| `/api/cloud/destinations/{id}/test` | POST | Bucket reachability + conditional-create probe (`{ok,category?,conditionalCreate}`) |
| `/api/cloud/send` | POST | Start a cloud send job (`202 {jobId}`; `409` conflict; `412` missing identity/credentials) |
| `/api/cloud/restore` | POST | Restore a chain into a **new** dataset (`202`; `409`; `412` raw key missing) |
| `/api/cloud/verify` | POST | Verify `structure` (default) or `content`; reports all missing/bad indices |
| `/api/cloud/jobs` | GET | Running first, then newest finished (max 20) |
| `/api/cloud/jobs/{id}` | GET, DELETE | Job detail / request cancellation (`409` when already finished) |
| `/api/cloud/chains?destination=&source=` | GET | Stored signed chains for one source |
| `/api/cloud/schedules` | GET, POST, DELETE | Cloud schedules: list / upsert (fans out per destination) / delete (`?id=`) |
| `/api/shares` | GET, POST | List / create |
| `/api/shares/{name}` | PUT, DELETE | Update / delete |
| `/api/shares/paths` | GET | Shareable dataset paths + ZFS base |
| `/api/shares/status` | GET | Rendered revision + what the node has applied |
| `/api/folders` | GET, POST | Easy-mode folders: list enabled browseable SMB-rooted folders + advanced datasets / compose dataset, root ownership, SMB share, ACL preset and optional keep-versions schedule transactionally (FR-EASY-05/06) |
| `/api/folders/{name}` | DELETE | Delete a folder (`?confirm=<folder name>`; typed confirmation, compare-and-delete share and GUID-bound dataset-destroy guards, schedule cleanup/restore; FR-EASY-07) |
| `/api/virt/capabilities` | GET | Node virtualization preflight (FR-VMT-01) |
| `/api/virt/vms` | GET, POST | VM records merged with live state / create (dataset + record + push) |
| `/api/virt/vms/{name}` | GET, PUT, DELETE | Detail / update (pool, `disk.format`, `disk.bus`, `disk.sourceImage` immutable; size change 409) / delete (`?confirm=<name>`; fail closed unless vmd reports `stopped`) |
| `/api/virt/vms/{name}/start` `stop` `force-stop` `restart` | POST | Lifecycle actions (stop = graceful ACPI; restart = force-stop + start) |
| `/api/virt/vms/{name}/snapshots` | GET, POST | List / create a ZFS snapshot of the VM dataset |
| `/api/virt/vms/{name}/snapshots/{snap}/restore` | POST | `zfs rollback -r` (`?confirm=<name>`; fail closed unless vmd reports `stopped`; newer snapshots lost) |
| `/api/virt/images?pool=` | GET | Per-pool library listing (imports + last errors included) |
| `/api/virt/images/upload?pool=&name=&offset=&final=` | POST | One upload chunk (`application/octet-stream`; one of the two binary-body exemptions with the FR-FILE upload chunk route, FR-FILE-11) |
| `/api/virt/images/import` | POST | Server-side URL import (202; SSRF-guarded in the supervisor) |
| `/api/virt/images/{name}?pool=` | DELETE | Delete a library file |
| `/api/ws/vm/{name}/vnc` | GET | Console preflight (plain) / RFB bridge (websocket upgrade) |
| `/api/shares/apply` | POST | Re-render and push the configuration to the node |
| `/api/shares/config/samba` `/nfs` | GET | Generated configs |
| `/api/notifications` | GET | Notification settings/state |
| `/api/notifications/test` | POST | Send test push |
| `/api/notifications/webhook` | GET, PUT, DELETE | Webhook channel settings / update / reset (FR-ALT) |
| `/api/notifications/webhook/test` | POST | Send a test webhook (FR-ALT-06) |
| `/api/notifications/smtp` | GET, PUT, DELETE | SMTP channel settings / update / reset (FR-ALT-07) |
| `/api/notifications/smtp/test` | POST | Send a test email (FR-ALT-07) |
| `/api/notifications/syslog` | GET, PUT, DELETE | Syslog channel settings / update / reset (FR-ALT-09) |
| `/api/notifications/syslog/test` | POST | Send a test RFC 5424 message (FR-ALT-09) |
| `/api/notifications/policy` | GET, PUT | Capacity/quota alert thresholds and the re-arm margin (FR-ALT-10/11) |
| `/api/network` | GET | Host network inventory: hostname, resolvers and physical links (§3.12) |
| `/api/network/changes` | POST | Start a guarded network change (`202`; `409` while pending or during an upgrade) |
| `/api/network/changes/{id}` | GET | Change phase, target address, deadline and error |
| `/api/network/changes/{id}/revert` | POST | Apply the saved previous config now (`202`) |
| `/api/remote-access/netbird` | GET | Read-only NetBird status: enabled, management URL, `ext-netbird` service state, `wt0` NetBird IP, connected, last apply/poll, `setupKeyPending`, `cleanupFailed`, `managedDomain`, `managementHostname`, `dashboardUrl`, `rescueDashboardUrl`, `managementDns`, `managementRouteError`, `managementCertSanError`, `managementAutheliaError`; never the key (FR-NB-06/09/11) |
| `/api/remote-access/netbird` | PUT | Enrol NetBird with a one-off `{setupKey, managementUrl?, allowPrivateManagementUrl?}` (admin, audited, key never echoed); validates URL/SSRF and applies the guarded `ExtensionServiceConfig` (FR-NB-02…05) |
| `/api/remote-access/netbird` | DELETE | Remove the `ExtensionServiceConfig` document, purge the setup-key Secret, clear settings, remove the owned `nas.<domain>` A record and dashboard routes; no server-side peer deletion claim (FR-NB-01/04/09/10) |
| `/api/buddy/v1/status` `/backups` | GET | Receiver report to a peer: free space, stored bytes, quota, sources, last backup (§3.8) |
| `/api/buddy/v1/chains/{source}` | GET | Every stored chain of a source, newest first (a restore replays them in order) |
| `/api/buddy/v1/chunks/{source}` | GET, PUT | List / fetch / upload one sealed chunk (`?chain=&index=`) |
| `/api/buddy/v1/manifest/{source}` | GET, PUT | Fetch / publish the signed manifest of a chain |
| `/api/buddy/v1/prune/{source}` | POST | Keep the newest N chains |
| `/api/buddy/v1/enroll` | POST | Single-use token bootstrap: authorize a new peer key (the only unsigned buddy route) |
| `/api/buddy/status` | GET | Owner view: free space, peers, stored backups |
| `/api/buddy/peers` | GET, POST, DELETE | List / authorize / revoke peer keys (authenticated session required) |
| `/api/buddy/identity` | GET, POST | This instance's key material: report the public key / create it (`replace` required to overwrite) |
| `/api/buddy/send` | POST | Back a local dataset up to a buddy: `202 {"jobId"}` immediately, then snapshot, incremental by GUID, stream `zfs send` into the push under a server-owned context |
| `/api/buddy/jobs` | GET | List async send jobs (running + recent finished) |
| `/api/buddy/jobs/{id}` | GET, DELETE | Job detail incl. progress / cancel a running send (resume state is kept) |
| `/api/buddy/schedules` | GET, POST, DELETE | Scheduled backups: list / create-or-update / delete (`?id=`) |
| `/api/buddy/restore` | POST | Restore a buddy's backup into a local dataset (whole chain sequence), or `verify` to hash it without touching ZFS |
| `/api/metrics` | GET | Live `SystemMetrics` (§3.5) |
| `/api/dashboard` | GET | Dashboard view model + live pools |
| `/api/mcp` | GET, PUT | MCP endpoint state (enabled, endpointUrl, tokens without hashes, recent calls) / toggle (§3.14) |
| `/api/mcp/tokens` | POST | Create a scoped bearer token; the plaintext is shown once (§3.14, SEC-17) |
| `/api/mcp/tokens/{id}` | DELETE | Revoke a token |
| `/mcp` | POST, GET | The MCP endpoint itself: Streamable HTTP, bearer-token guarded, no Authelia (§3.14) |
| `/api/files/*` | GET, POST, PUT, DELETE | File browser (FR-FILE; A2/C2/C3 implemented): roots, paged list, stat, download/preview, mkdir/rename/move/copy/delete, trash list/restore/empty, upload sessions, jobs; baseline, MCP refused |
| `/api/share-links/*` | GET, POST, DELETE | Share links (FR-LINK; B1 implemented): users manage their own, admins see/revoke all; audited; never returns a lost token |
| `/api/search` | POST | Search one dataset or all readable datasets (FR-RAG) |
| `/api/search/ask` | POST | Streamed cited answer for one dataset (FR-RAG) |
| `/api/ai/*` | GET, PUT, POST | Model connections and per-dataset indexing settings, admin-only, audited; keys write-only (FR-RAG) |
| `/s/*` on `:8081` | GET, POST | Share-link pages on the isolated listener, no Authelia (FR-LINK, SEC-21; B1 implemented) |
| `/api/ws/logs` `/api/ws/exec` | WS | Streams (§3.6) |
| `/*` | GET | UI static assets (legacy `/var/naslos/ui` path; the served UI is the `naslos-ui` deployment) |

FR-RBAC Phase 2 is enforced by one `require_role` middleware after
`require_auth`: every route in this table except `/api/health`, `/api/ready`,
`/api/auth/me`, `/api/dashboard`, `/api/metrics`, the signed-in baseline file /
share-link / search routes below and the self-authenticating Buddy/MCP
surfaces remains **admin-only** (`naslos_admins`). The authoritative
per-route table is `rust/api/src/rbac.rs`; the intended Phase 4
read-only/operator classification is in
[`docs/rbac-audit.md`](rbac-audit.md) §3–§4. Until that reclassification lands,
operator and read-only users receive `403` on owner routes. The implemented
new routes' tiers are:
- FR-FILE `/api/files/*` — signed-in baseline and MCP tokens refused
  (FR-FILE-08);
- FR-LINK `/api/share-links/*` — signed-in baseline, with users managing their
  own links and admins seeing/revoking all (FR-LINK-08);
- FR-RAG `/api/search` and `/api/search/ask` — signed-in baseline with a live
  per-user permission check on every hit (FR-RAG-16/17), while `/api/ai/*`
  stays admin-only;
- `/s/*` on `:8081` — not behind Authelia (SEC-21).

The `/files` UI is implemented in `ui/src/lib/files/api.ts` against the
request shapes in [api.md](api.md#file-browser-and-share-links-fr-filefr-link);
the `/api/files/*` handlers (A2), `/api/share-links/*` (B1),
`/api/ai/*` (C1/C2) and `/api/search` + `/api/search/ask` (C3) are implemented.

### 4.3 `naslos-agent` routes (host-level)

| Route | Methods | Notes |
| --- | --- | --- |
| `/health` | GET | Liveness |
| `/api/v1/pools` | GET | `zpool list` plus each active pool's member `disks` and `topology` (`mirror`/`raidz1`/`raidz2`/`raidz3`/`single`, from the `zpool status -L` config tree; member aliases resolve under the host `/dev` or fail closed). `?strict=true` (`true`/`1`/`yes`) fails if any `zpool status`/member read fails, mapped to `502` with a sanitized failure reason; `false`/`0`/`no`/absent is best-effort; any other value is `400` |
| `/api/v1/pools/import` | GET, POST | `zpool import`; GET lists importable pools with member `disks` and `topology` parsed from the `zpool import` config tree (member aliases resolve to kernel disks or fail closed; mixed data-vdev classes fail closed as empty topology) |
| `/api/v1/pools/{name}` | GET, DELETE | Status/iostat / destroy |
| `/api/v1/pools/{pool}/scrub` | POST | Start `zpool scrub <validated pool>` (FR-STO-11) |
| `/api/v1/pools/{pool}/cache` | POST, DELETE | Add / remove an L2ARC (`cache`) vdev member |
| `/api/v1/zfs/arc` | GET, PUT | Read ARC stats & configured limit / update `/sys/module/zfs/parameters/zfs_arc_max` |
| `/api/v1/disks/health` | GET | Per-disk SMART + ZFS health (FR-DHK) |
| `/api/v1/datasets/{pool}` | GET, POST | List / create datasets |
| `/api/v1/datasets/{dataset}` | PUT | Set the allow-listed editable properties (`{options}`, FR-STO-17) |
| `/api/v1/snapshots/{pool}` | GET, POST, DELETE | List (add `?paths=true` for full `dataset@snap` paths) / create (optional `recursive`) / destroy one snapshot (`?name=`) (FR-STO-10). A destroy is refused while the snapshot has a hold or clone (FR-STO-18/20) |
| `/api/v1/snapshot-details/{dataset}` | GET | Snapshots with exact `used`/`refer` bytes, holds, clones and `user:naslos:schedule` ownership (FR-STO-18/19) |
| `/api/v1/snapshot-holds` | POST, DELETE | Hold (`{dataset,name,tag}`) / release (`?dataset=&name=&tag=`) a snapshot; the tag is validated and argv-only (FR-STO-18) |
| `/api/v1/snapshot-clone` | POST | Clone `{dataset,name,target}`; target must be a validated new name in the same pool (FR-STO-20) |
| `/api/v1/dataset-promote` | POST | Promote a clone `{dataset}` (FR-STO-20) |
| `/api/v1/rollback/{dataset}` | POST | Roll back `{name, destroyNewer?}` (FR-STO-19); refuses newer snapshots that are schedule-owned, held or cloned |
| `/api/v1/snapshot-properties/{dataset}` | GET, PUT | List snapshots as `{path, schedule}` from `user:naslos:schedule` / record the owning schedule (`{name, schedule, recursive}`); only that fixed property, argv-only (FR-STO-10) |
| `/api/v1/quotas/{dataset}` | GET, PUT, DELETE | Per-user/per-group usage and quotas by numeric POSIX id (FR-QUO). GET returns `{dataset, users:[{id,usedBytes,quotaBytes}], groups:[…]}`; PUT `{kind:"user"\|"group", id, bytes}`; DELETE `?kind=&id=` clears (`none`). Names never reach the agent |
| `/api/v1/zfs/send/{dataset}` | GET | Stream `zfs send`; optional `to`, `from`, `raw`, `recursive=true`, `estimate=true` (FR-BUD-12, FR-REP-03) |
| `/api/v1/zfs/receive/{dataset}` | POST | Stream a body into `zfs receive`; optional `force=true` (FR-BUD-12; replication sets it only for a full send and never for an incremental) |
| `/api/v1/zfs/snapshots/{dataset}` | GET | Snapshots as `{dataset, name, guid, created}`; `?recursive=false` lists only the dataset's own snapshots (FR-BUD, FR-REP-03) |
| `/api/v1/shares/config` | PUT | Write the API-rendered share config to the host (atomic) |
| `/api/v1/shares/status` | GET | Applied revision + rendered share counts |

---

## 5. Data models (normative JSON)

- **DM-1 Person**: `{ "uid", "displayName", "email", "uidNumber", "enabled": bool, "groups": ["short-name", …] }`
- **DM-2 Group**: `{ "cn", "description?", "members": ["uid", …] }` — `members` MUST be an array (possibly empty), `description` omitted when empty.
- **DM-3 Pool**: `{ "name", "size", "alloc", "free", "usagePercent", "health" }` — sizes in bytes, parsed from human `zpool list` output.
- **DM-4 Share**: `{ "name", "path", "protocol": "smb"|"nfs", "description", "readOnly": bool, "browseable": bool, "allowedHosts": [], "validUsers": [], "validGroups": [], "timeMachine": bool, "noRootSquash": bool, "shadowCopies": bool, "audit": bool, "createdAt", "enabled": bool }` — `path` MUST be inside the ZFS base and MUST NOT contain a `.zfs` component; the three list fields MUST be arrays (never `null`, including when read back from disk); `validUsers` entries render bare and `validGroups` entries render as `@group` in `smb.conf` (FR-SHR-07/12); `shadowCopies` and `audit` default to false and are valid only for `smb` (FR-SHR-14/15).
- **DM-5 SystemMetrics**: see FR-MET-03. CPU also carries `model`, `temperatureC` (nullable), and `perCore[]` (`core`, `usagePercent`, optional `frequencyMhz`). `updatedAt` is RFC 3339; before the first successful collection it is the Go zero time and consumers MUST treat it as "no data yet".
- **DM-6 DiskHealth**: `{ "smartctlAvailable": bool, "error": string, "temperatureWarningC": number, "wearWarningPercent": number, "disks": [{ "device", "size", "isSystemDisk", "model", "serial", "busPath", "type", "signatures": [], "inPool"?, "smart": { "available", "enabled", "health": "PASSED"|"FAILED"|"UNKNOWN", "temperatureC"?, "powerOnHours"?, "wearPercent"?, "reallocatedSectors"?, "pendingSectors"?, "uncorrectableSectors"?, "mediaErrors"?, "errorCount"?, "standby", "message" }, "zfs"?: { "pool", "vdev", "state", "readErrors", "writeErrors", "cksumErrors" }, "selfTest"?: { "device", "lastShortStarted"?, "lastLongStarted"?, "lastShort"?: { "kind", "status", "passed", "hours"?, "result", "finishedAt" }, "lastLong"?: { "kind", "status", "passed", "hours"?, "result", "finishedAt" }, "pending"?: { "kind", "startedAt" } } }] }` — `smart.available:false` is normal for virtio/USB/RAID devices and MUST NOT fail the endpoint (FR-DHK-02/03); `selfTest` is present only after the scheduler has touched the disk (FR-DHK-07).
- **DM-7 Vm**: `{ "name", "pool", "cpu", "memMiB", "autostart": bool, "firmware": "uefi"|"bios", "secureBoot": bool, "tpm": bool, "desired": "running"|"stopped", "disk": { "sizeGB", "format": "qcow2"|"raw", "bus": "virtio"|"sata", "sourceImage"?: "isos/<file>" }, "net": { "mode": "nat"|"lan", "forwards": [{ "host", "dst" }], "nic"? }, "cloudInit"?: { "hostname", "user", "sshKeys": [] }, "iso"?: "isos/<file>" | null }`. `name` is a DNS-1123 label; `secureBoot` is omitted in pre-FR-VMT-12 records and defaults to `false`; `tpm` is omitted in pre-FR-VMT-13 records and defaults to `false`; `net.mode` defaults to `nat` and `net.nic` is absent in pre-FR-VMT-04 records, and `net.nic` names the **bridge** (not its member NIC) and is required in `lan`, forbidden in `nat` (FR-VMT-04); live fields (`state`: "running"|"stopped"|"unknown", `pid`, `cpuPercent`, `memUsedMiB`, `unexpectedExit`, `lastError`) are merged in responses and MUST NOT be persisted; the console credentials (`vncPort`, `vncPassword`) appear only in the `/api/ws/vm/{name}/vnc` preflight, never in list or detail payloads (FR-VMT).
- **DM-8 StorageSchedule**: `{ "id", "kind": "snapshot"|"scrub", "target", "cadence": "hourly"|"daily"|"weekly", "runAt", "keep": number, "recursive": bool, "enabled": bool, "lastRun"?, "lastResult"?, "lastError"?, "nextRun"? }`. `target` is a dataset path for `snapshot` and a pool name for `scrub`; `keep` is always 0 for `scrub`; `lastResult` is `ok`/`failed`/`skipped`/`started` (a scrub is `started` until its scan line reports completion). Timestamps are RFC 3339 UTC (FR-STO-10/11).
- **DM-9 ConfigExport**: `{ "kind": "naslos-config-export", "schemaVersion": 1, "generatedAt", "naslosVersion", "baseDomain", "shares": [DM-4 without createdAt], "storageSchedules": [DM-8 without lastRun/lastResult/lastError/nextRun], "buddySchedules": [{ "id", "dataset", "source", "receivers": [], "cadence", "runAt", "pruneKeep", "enabled" }], "cloudDestinations": [{ "id", "name", "endpoint", "region", "bucket", "prefix", "pathStyle", "allowInsecureHttp", "enabled" }], "cloudSchedules": [{ "id", "dataset", "destinations": [], "cadence", "runAt", "keepLineages", "enabled" }], "domains": [{ "baseDomain", "dnsProvider", "providerConfig": {}, "acmeEmail", "environment", "primary", "sso", "appRecordsDdnsEntry": string|null }], "ddnsEntries": [{ "id", "provider", "zone", "record", "recordType", "ttl", "enabled", "providerConfig": {} }], "apps": [{ "name", "source", "channel", "chartVersion", "baseDomain", "exposure": { "subdomain", "tls", "auth", "level", "localOnly", "protectedPaths": [], "internet", "peers": [], "service", "port", "scheme" }, "datasets": [], "privileged", "env": [{ "name", "secret" }], "values"?: {}, "redactedKeys": [], "valuesOmitted": bool }], "datasetRegistry": [{ "name", "hostPath", "shared", "warningAcknowledged" }], "nodeSettings": { "buddy": { "receiveEnabled": bool, "receiveDataset": string }, "ups": { "enabled": bool, "host": string, "port": number, "upsName": string, "shutdownTrigger": string, "batteryPercent": number, "onBatterySeconds": number, "gracefulVmTimeoutSeconds": number }, "smartSelfTests": { "enabled": bool, "shortRunAt": string, "longRunAt": string, "skipStandby": bool, "skipDuringScrub": bool }, "dr": { "enabled": bool, "cadence": string, "runAt": string, "keep": number, "cloudDestinations": [], "buddyReceivers": [] }, "setup": { "completed": bool, "completedAt": string|null, "steps": {}, "defaultMode": "easy"|"advanced" }, "server": { "displayName": string, "timezone": string }, "ai": { "connections": [{ "id": string, "name": string, "provider": string, "baseUrl": string, "embeddingModel": string, "embeddingDimension": number|null, "answerModel": string, "privateNetwork": bool, "enabled": bool }], "datasets": [settings without API keys] } } }`. Every list section is an array, never `null` (`nodeSettings` is the one object section). No field may carry a credential value, credential Secret name, solver body, the Buddy identity/KEK or Kubernetes Secret data; `values` excludes the catalog's secret-marked keys at any depth, is omitted entirely when `valuesOmitted` is true, and `providerConfig` contains only keys the provider schema declares non-secret (free-form credential templates such as the generic DDNS `updateUrl`/`body` are omitted). The `nodeSettings.ai` section carries secret-free connection metadata and per-dataset indexing/consent settings (no `apiKey`, no `hasApiKey`); `shareLinks`/`remoteAccess` are live node toggles and are not exported. Import consumes this exact shape (FR-CFG-04); app records and API-owned `nodeSettings` are validated/reported skipped because installing them needs the catalog or `/api/ai/*` path.
- **DM-10 ReplicationJob**: `{ "id", "source", "destination", "snapshot"?, "recursive": bool, "pruneKeep"?: number, "state": "running"|"succeeded"|"failed"|"cancelled", "startedAt", "finishedAt"?, "progress": { "bytes", "estimatedBytes" }, "incremental": bool, "estimatedBytes"?, "result"?: { "status": "replicated"|"up-to-date", "source", "destination", "snapshot", "baseSnapshot"?, "baseGUID"?, "toGUID"?, "incremental": bool, "recursive": bool, "bytes", "estimatedBytes", "prunedSnapshots", "retentionError"?, "durationSeconds" }, "error"? }`. Jobs are in memory; `snapshot` is empty until the job creates one; timestamps are RFC 3339 UTC (FR-REP-01/06).
- **DM-11 CloudDestination / DestinationInput / Chain**: `Destination = { "id", "name", "endpoint", "region", "bucket", "prefix", "pathStyle": bool, "allowInsecureHttp": bool, "enabled": bool, "credentialsManaged": bool, "hasAccessKey": bool, "hasSecretKey": bool, "hasSessionToken": bool, "conditionalCreate": bool, "createdAt", "lastTestAt"?, "lastError"? }`; `DestinationInput` is the editable fields plus write-only `accessKeyId?`, `secretAccessKey?`, `sessionToken?`, `credentialsSecret?` (blank keeps; there is no clear-token flag in WP-1). `Chain = { "chain", "lineage", "kind": "full"|"incremental", "fromSnapshot", "toSnapshot", "fromGuid", "toGuid", "sequence", "createdAt", "chunks", "plainBytes", "raw": bool }` — `chain` is the link id used by restore/verify, `lineage` the full's id; `raw` means a dataset key is required to restore (FR-REP-11/12).
- **DM-12 CloudJob / CloudSchedule**: `CloudJob = { "id", "kind": "send"|"restore"|"verify", "destination", "source", "dataset"?, "state": "running"|"succeeded"|"failed"|"cancelled", "startedAt", "finishedAt"?, "error"?, "progress": { "chunk", "totalChunks"?, "plainBytes", "uploaded", "skipped", "link"?, "links"? }, "result"?: { "chain", "snapshot", "kind", "plainBytes", "pruned"?, "chunks"?, "missingIndices"?: { [chain]: number[] }, "badIndices"?: { [chain]: number[] } } }`; `CloudSchedule = { "id", "dataset", "destinations": [id], "cadence": "hourly"|"daily"|"weekly", "runAt"?, "keepLineages", "enabled", "lastRun"?, "lastResult"?, "lastError"?, "nextRun"?, "destinationResults"?: { [id]: "ok"|"failed: <category>" } }`. One running job per `(destination, source)`; restore also holds its target dataset (FR-REP-11/13).

---

## 6. Non-functional requirements

- **NFR-1 Performance** — Dashboard data MUST be at most ~5 s stale
  (FR-MET-02/08). UI auto-refresh MUST NOT stack requests.
- **NFR-2 Talos compatibility** — Talos upgrades MUST remain clean; Naslos
  MUST NOT modify the Talos base image.
- **NFR-3 Security** — see §2.2 (SEC-1…SEC-22).
- **NFR-4 Resilience** — The API MUST return usable (non-crashing) responses
  when a dependency is down: LDAP failures yield `503` with the underlying
  cause (FR-IDN-11) while non-identity features keep working (FR-IDN-12); the
  UI MUST show errors, never silently freeze. A failed catalog load MUST leave
  a closable error instead of a blank modal, and a failed per-section fetch
  MUST show a retry in that section. A component MUST also survive a
  **node reboot**: startup MUST NOT depend on another component already being
  resolvable, or it will crash-loop in the race (nginx resolving the API host
  name at boot was exactly that failure, so the UI waits for the name first).
- **NFR-5 Footprint** — UI assets MUST be minimized (e.g. the logo ships as a
  128×128 PNG, not the 1254×1254 original).

---

## 7. Acceptance criteria & verification

> **Status note (2026-10-24).** Rows below that name `Test…` functions refer to
> the deleted Go suite; the Rust equivalents live in `rust/api/tests/` and the
> crate unit tests, and the mapping (including the rows whose test did not
> survive the port) is in `docs/AUDIT-2026-10-24.md`. The Playwright rows are
> still authoritative.

The authoritative executable acceptance suite is the Playwright suite in
`ui/tests/` against a live deployment:

| Test | Verifies |
| --- | --- |
| `dashboard.spec.ts` — live node metrics | FR-MET-03/04/05, FR-IDN-08 (live values, non-zero memory/cores, no zero-time) |
| `dashboard.spec.ts` — zfs pools | FR-STO-06, FR-MET-07 |
| `storage-schedules.spec.ts` — schedules | FR-STO-10/11 (create/edit/remove a snapshot schedule on a dataset, scrub schedule validation, API refusals; no user snapshot is touched) |
| `replication.spec.ts` — replication page | FR-REP-10 (identical pair refused in the browser, nested pairs and the retention bound refused by the API, a job to a terminal result, the history row, and the encrypted-source free-path/raw hint with a mocked API; throwaway datasets only) |
| `zvols.spec.ts` — block volumes on the pool page | FR-ZVOL-04 (create → resize → typed-confirm destroy, API validation refusals; a throwaway zvol only) |
| `dataset-lifecycle.spec.ts` — dataset properties, snapshots, rollback, clone | FR-STO-17…20 (edit properties, create/hold/release/destroy snapshots with typed confirm and hold/clone refusals, newer-snapshot and held-snapshot rollback refusals, clone + promote; a throwaway dataset only) |
| Per-user/per-group quotas (no live spec yet) | FR-QUO-01…04 covered by the Rust agent/API tests listed in §3.1.6; FR-QUO-05 is implemented in the pool-page modal but has no Playwright row yet (open verification row; the live drill would set and clear a quota for a throwaway directory identity only) |
| `disk-health.spec.ts` — per-disk inventory | FR-DHK-02/03/04/07 (API/UI shape, SMART-unavailable path, run-now actions, self-test settings validation) |
| `dashboard.spec.ts` — auto-refresh | FR-MET-08 (5 s re-render without reload) |
| `dashboard.spec.ts` — CPU detail | FR-MET-11/12 (model, load averages, one bar per core, unavailable-temperature note) |
| `TestAddressesByLink`, `TestAddressesByLinkPrefersIPv4OverIPv6` | FR-MET-10 (routable IPv4 over IPv6, no loopback/link-local, no address for an unnamed link) |
| Live dashboard shows each interface with its IP (`eth0` → the node's address) | FR-MET-10 |
| `users.spec.ts` | FR-IDN-02, FR-IDN-08, **FR-IDN-14** (the edit dialog states the share timing and the stale-session caveat) |
| `groups.spec.ts` (both) | FR-IDN-06, FR-IDN-08 |
| `e2e.spec.ts` — full lifecycle | FR-IDN-01…05, FR-STO-07 (group add-member), delete paths |
| `shares.spec.ts` — smb:// address | FR-SHR-09 |
| `shares.spec.ts` — group restriction + AFP absent | FR-SHR-07, FR-SHR-02 (no AFP offered) |
| `logo.spec.ts` | NFR-5, asset served as real PNG (SPA-fallback guard) |
| `network.spec.ts` — inventory and client validation | FR-NET-01/02 (hostname, resolver and link shape; invalid CIDR/gateway blocked in the browser with no POST) |
| `remote_access::tests` — NetBird unit suite | FR-NB-02/03/04/05/06/07/08/09/11 (key never echoed, 0600 private patch file deleted, SSRF cases, guarded revert, replacement document shape, status mapping, certSAN gating, alert transitions, management A record lifecycle/adoption/conflict/error, no-domain rescue) |
| `dnsrecords::tests` — managed DNS A record suite | FR-DNS-09, FR-NB-09 (A record planning, OVH/Cloudflare create/update, adoption/conflict, error state preserves identity) |
| `routing::tests` — remote dashboard route suite | FR-NB-10/11 (nas.<domain> UI/API/Authelia/allowlist/TLS, /api/metrics excluded, authelia namespace, raw-IP rescue route, CIDR list sourceRange) |
| `routing::private_exposure_routing_tests` — Private app route suite | FR-NB-15 (LAN+NetBird allowlist on every Private route, per-host routes and per-domain TLS Secrets/Authelia URLs, managed SSO requirement, single-host collapse/extra-route cleanup, missing-CIDR/TLS refusal, Local LAN-only, Public un-allowlisted) |
| `dnsrecords::private_exposure_tests` — Private app DNS suite | FR-NB-14 (A-only to NetBird IP, never CNAME, connect/disable/IP change, adoption/conflict, level-switch and rename ordering, pendingCleanup preservation/retry, domain-scoped removal preserving other domains, legacy empty-base fallback, startup preservation) |
| `apps::exposure_level_tests` — exposure level model suite | FR-NB-13 (legacy migration, legacy flag sync, both-off fail-safe, Private TLS requirement, catalog `levels` capability, store load, DM-9 projection, catalog retry selection, Private managed-host uniqueness) |
| `apps::route_lock_tests` — route/exposure reconcile suite | FR-NB-13/16 (remote-exposure change-only reconcile, managed-domain host-collision revalidation) |
| `remote_access::tests` — remote access suite | FR-NB-14/16 (provider/credential rotation cleans owned Private records before overwriting the Secret, 502 on cleanup failure) |
| `authelia::tests` — SSO fragments suite | FR-APP-15, FR-NB-10/11 (cookie coverage, admin two_factor rules before one_factor for all SSO domains and raw-IP host) |
| `upgrade::overrides::tests` — override rebuild suite | FR-NB-10 (scalar and list CIDR overrides preserved) |
| `netbird.rs` — NetBird route integration test | FR-NB-01/02/04/06 (non-admin 403, key absent from argv/audit/responses, Secret in `naslos-keys`, `try` then replacement patch, DELETE) |
| `network.spec.ts` — hub navigation | The Settings → Network card reaches `/settings/network` |
| `mcp.spec.ts` — MCP settings | FR-MCP-01/02/03/07 (disabled-by-default view, token create/reveal-once/revoke flow, scope choice, recent-calls table; leaves the endpoint disabled and no tokens behind) |
| `session.spec.ts` — expiry challenge (mocked) | FR-IDN-18 (an HTML 401 and a followed redirect to the portal both navigate to `/authelia/?rd=<current page>`; a genuine JSON 401 keeps the page and renders the API error) |
| `account.spec.ts` — self-service account | FR-IDN-21 (identity, password form, the 2FA portal link, and a client-side mismatch that never calls the API; FR-IDN-19/20 need a live LDAP drill) |
| `setup.spec.ts` — first-run setup and Easy/Advanced shell | FR-EASY-03/04 (admins redirect to `/setup` only while incomplete, non-admins see setup-in-progress, failed identity is not non-admin, focus refresh recovers both sides, Skip setup completes and releases the redirect, Settings re-runs the wizard only for admins, Easy/Advanced nav and the server-side preference toggle; all shell APIs mocked so the spec is deterministic on a `completed=true` node) |
| `a11y.spec.ts` — easy/advanced shell and setup page | FR-EASY-04 (axe-clean in dark and light themes in both modes) |
| `folders.spec.ts` — Easy Folders page (mocked) | FR-EASY-08 (Easy nav reaches `/folders`, folders and advanced datasets listed, wizard preset/permission/keep-versions request, pool retry, protocol from payload, API error only in top alert, rollback left-behind error shown, typed-confirmation delete, axe-clean in both themes; every API mocked, preview skip guard) |
| `files.spec.ts` — file browser and role-filtered navigation (mocked) | FR-FILE-15, FR-EASY-04 non-admin sidebar, FR-LINK-08 UI (loading/error+Retry/empty states, folder browse and breadcrumbs, table/grid views, paged Load more, locked-dataset deep link guard, keyboard navigation and multi-select, preview including HTML/SVG download-only safety, mkdir/rename/copy/move-job/delete operations, chunked upload queue with pause/resume/cancel and reload resume, drag-and-drop upload, trash list/restore/typed-empty, My links create with one-time URL/list including existing links/revoke with maxDownloads, admin share-link controls save enable/public reach/max expiry, non-admin sidebar only Dashboard/Files/Search/Account in Easy and Advanced while admin navigation stays, Datasets/Folders/Shares links to `/files`, mobile layout, axe-clean in both themes; every API mocked with preview skip guard) |
| `search.spec.ts` — search and cited Ask (mocked) | FR-RAG-16…21 UI (non-admin search, single/all scope, kind and Cloud/Local badges, Open in Files links, Load more, notices, empty/error states, streamed Ask with citations and browser-only history, disabled Ask without an answer model and consent/disabled-indexing states, injection/HTML escaping with no external image/links, stale-request cancellation, offset-cap paging, long-history truncation, selector disabled while streaming, axe-clean in both themes, keyboard/mobile; every provider/API mocked) |
| `ai-settings.spec.ts` — model connections (mocked) | FR-RAG-01…04 UI (settings-hub link, add/edit/delete, preset prefill, private-network warning, write-only key masking, draft/saved test success and dimension mismatch, axe-clean) |
| `ai-indexing.spec.ts` — per-dataset indexing (mocked) | FR-RAG-05/06/11/14 UI (dry scan counts, encrypted warning, cloud consent naming provider+dataset, separate answer-provider consent, local provider without consent, disable + delete index, read-only refusal, chunk-cap warning, OCR language selection, accessibility) |
| `easy-home.spec.ts` — Easy Home health cards (mocked) | FR-EASY-20 (five cards with plain-language statuses and links, per-card loading/error+Retry/empty states, degraded/locked/UPS/update variants, no-update-check neutral state, blocked-reason warn state with "Up to date" absent, backup source composition with all `503` sources treated as not configured and no partial note, partial notification-channel failure note, non-admin degradation with admin endpoints mocked `403` and asserted unrequested plus the admin-only alert settings note, Advanced dashboard unchanged, axe-clean in both themes) |
| `setup-wizard.spec.ts` — first-run setup wizard (mocked) | FR-EASY-10/11/12/13/14/15 (welcome health cards and partial-failure retry, focus moves to step headings, `aria-current="step"`, keyboard stepper, server basics/timezone helpers, resume and skip (optional steps only; Finish has no Skip button), per-serial erase consent and prototype-named serial safety with no unticked serial sent, zero-data plan without eraseConsent, 409 re-plan, running-job 409, expired-token refresh, exact start-fresh confirmation, import with keep box and selection reconciliation, job progress polling/transient error recovery/404 stop, folder presets and load-error retry, people and partial-failure refresh, alerts SMTP save/test-send, starter-pack filtering against the catalog and Easy install defaults, installed-list retry, finish/complete/dashboard, axe-clean every distinct step layout in both themes; every API mocked, preview skip guard) |
| `easy-apps.spec.ts` — Easy Apps curated grid and exposure (mocked) | FR-EASY-21/22 (curated order, Advanced apps page unchanged, catalog/folder loading/error/empty states, domain loading/failure+Retry/no-base-domain states, app-detail empty state for an empty body and a 404, enabled/browseable exact-mountpoint SMB folder rule including subfolder/disabled/non-browseable/NFS exclusion mixed-case and supplementary-character code-point tie-break, registry-name payload mapping and disabled unregistered/locked/occupied folders, PUID/PGID override only with a folder, Local/Public mapping onto `localOnly`, unsafe Public exposure with `auth: false` and explicit confirmation, Public and Private disabled when auth and TLS are both off even with N4 support and posted `localOnly: true` with no `level`, disabled Private with "Needs Remote access" and both `exposure.levels`/`exposure.level` N4 seams plus `level: 'public'` still defaulting to Local, privileged confirmation, install error, axe-clean grid and dialog in both themes) |
| `remote-access.spec.ts` — shared Remote access flow and exposure (mocked) | FR-NB-17, FR-EASY-10/20 (Easy/Advanced navigation reachability, account/policy instructions, password key cleared and never echoed, optional https management URL with unchecked and checked private-network opt-in payloads, pending poll to managed dashboard, disabled stale-live-fields Not set up, Disconnected reconnect form, raw-IP rescue caveat and Talos address, management errors and setupKeyPending, load retry and PUT error, confirmed Disconnect with no server-side deletion claim, disabled cleanup and enabled/disabled failed cleanup Clear cleanup with PUT 409 and DELETE recovery without auto-polling, connected setupKeyPending poll clearing, non-admin admin-only with no API call, wizard step 7 shared flow with reload/skip, Advanced install/configure exposure capability and Remote-access-state gating plus saved `level: private` and TLS-off fallback to Local, axe-clean in both themes; every API mocked with preview skip guard) |

Share serving, the account mirror and group access involve the node, so they
are additionally verified against the live VM (not by Playwright):

| Check | Verifies |
| --- | --- |
| `pdbedit -L`/`getent passwd` inside `naslos-samba` | FR-IDN-13 (a directory user with no node account resolves) |
| SMB login + read/write with a directory user's password | FR-IDN-13, FR-SHR-06 |
| Disable → `NT_STATUS_ACCOUNT_DISABLED`; enable → works again | FR-IDN-15 |
| Password change → new session accepted, timed | FR-IDN-14 (2.6–3.0 s at interval 3; 0.8–1.1 s at 1) |
| 8 changes ~0.4 s apart → final password wins | FR-IDN-16 |
| Group-restricted share: member OK / non-member refused | FR-SHR-07 |
| Remove member → revoked; add outsider → granted | FR-SHR-07, FR-SHR-11 |
| `POST /api/shares` on a non-dataset path → 400; `/api/shares/paths` lists datasets only | FR-SHR-01 |
| SMB write lands in the pool (`talosctl ls <dataset>`) and survives a pod restart | FR-SHR-01, FR-SHR-04 |
| `naslos-samba` logs each share path with its backing mount | FR-SHR-01 |
| `avahi-browse -rt _smb._tcp` lists the server at the LAN address | FR-SHR-08 |
| `netbios name` in `smb.conf` equals the advertised discovery name | FR-SHR-10 |
| Change the password from **Account** as a `naslos_users` member, then SMB login with the new one | FR-IDN-19 (uid from `Remote-User`; LDAP and the Samba NT hash both change) |
| Three wrong current passwords → `429` + `Retry-After`; a correct one clears the ban | FR-IDN-20 |
| Configure the Notifications SMTP relay, enrol a TOTP device, and receive the elevated-session code by email | FR-IDN-22 (`smtp` notifier; the filesystem code path is no longer used) |
| Remove the SMTP relay, enrol a second account, and read the code from `/config/notification.txt` | FR-IDN-22 (filesystem fallback stays safe) |
| Lock an admin out (clear the password + second factor) and recover from the recovery ZIP per `docs/operations.md` | FR-IDN-23 |

The file browser, share links and per-dataset search/Ask suites are
`rust/files/src/` unit tests, `rust/files/tests/permissions.rs` and
`worker_process.rs`, `rust/api/src/ai/`, `rag.rs`, `search.rs`,
`server/file_api.rs`, `server/files.rs`, `server/share_links.rs`,
`server/rag.rs`, `server/search.rs`, `share_links.rs`, `files.rs`,
`rust/api/tests/share_links.rs`, and the mocked Playwright specs above
(`cd ui && npm run test:mocked`); the live-drill and 7-day soak gates are
tracked in [1.0.0-candidate.md](1.0.0-candidate.md).

Rust tests cover the parts that need no node: `rust/identity/src/lib.rs`
(NT-hash known vectors against OpenSSL-computed values);
`rust/api/src/shares.rs` (smbpasswd and
extrausers rendering, stable group GIDs, access-list groups, NetBIOS name
sanitising, multichannel/shadow-copy/audit rendering, server globals against
credential-prompt loops, FR-SHR-13/14/15/19);
`rust/api/tests/shares_options.rs` (the SMB-only option contract, the `.zfs`
path refusal, and the options round-trip, FR-SHR-14/15/16/19);
`rust/api/src/shares/acl.rs` (fixed POSIX ACL presets, mode/entry mapping and
the service-account lockout guard, FR-ACL-01/02); `rust/api/src/server/`
(the user-edit membership diff, FR-IDN-04; the write-only ntfy token,
`TestNotificationsNeverReturnTheAuthToken`; the storage retention plan,
property-owned shadow-copy snapshot names (and the one-release legacy fallback)
and scrub scan classification, FR-STO-10/11;
the system config export allow-list and secret-exclusion canaries,
FR-CFG-01…03); and `rust/agent/src/shares/` (the 0600 passdb/shadow mirrors,
FR-IDN-13).

Buddy Backup is verified by the Rust suites in `rust/api/src/buddy/` and
`rust/api/tests/`, which run the real receiver over HTTP against the real
client (the case names below are the original Go suite's):

| Test | Verifies |
| --- | --- |
| `TestIdentityRoundTrip` | FR-BUD-03 (OpenSSH-form key, 0600 on disk, signatures verify with the public key only) |
| `TestEnvelopeRejectsTampering` | FR-BUD-04 (bit flip, truncation, wrong index, wrong source, wrong chain all fail) |
| `TestDEKWrapNeedsTheOwnersKEK` | FR-BUD-02 (a stranger's KEK cannot unwrap a chain; the wrapped key is chain-bound) |
| `TestManifestSignature` | FR-BUD-06 (edited metadata invalidates the signature; another key cannot sign for it) |
| `TestPushRestoreRoundTrip` | FR-BUD-02/06/07 (byte-identical restore, `unknown`/free space/last backup, and the receiver's files contain no plaintext) |
| `TestPushResumeUploadsOnlyMissingChunks` | FR-BUD-05 (killed push resumes: 2 skipped, 1 uploaded; a changed source is refused) |
| `TestReceiverRefusesTamperedChunk` | FR-BUD-10 (corrupted ciphertext fails authentication instead of restoring) |
| `TestScopeAndQuota` | FR-BUD-08 (out-of-scope source 403, quota 413) |
| `TestRequestAuthentication` | FR-BUD-03 (unsigned 401, unknown key 401, stale timestamp 401, replayed nonce 401) |
| `TestEnrollAuthorizesTheFirstKey` | FR-BUD-03 (single-use token; closed receivers refuse enrollment) |
| `TestPruneKeepsNewestChains` | FR-BUD-09 (prune removes the old chains, keeps the current one restorable) |
| `TestPruneNeverOrphansAnIncremental` | FR-BUD-09 (keep=1 on an incremental keeps its base; the sequence still restores) |
| `TestPushAbortsWhenTheContextIsCancelled` | FR-BUD-16 (cancelling aborts an in-flight chunk instead of waiting for the receiver) |
| `TestBuddyScheduleFanOutToSeveralBuddies` | FR-BUD-15 (two destinations get a job each, a dead one fails only itself, per-destination results recorded) |
| `TestBuddyScheduleReceiversValidation` | FR-BUD-15 (at least one receiver, every URL valid, duplicates collapsed) |
| `TestBuddySendRefusesADatasetTheHostCannotSee` / `TestBuddySendAllowsADatasetWithNoMountpoint` | FR-BUD-11 (a dataset mounted only inside a pod is refused before any snapshot; mountpoint none stays sendable) |

Local replication (`FR-REP`) is verified by the unit tests in
`rust/api/src/server/replication.rs`, the agent command-line tests in
`rust/agent/tests/zfs_backup.rs`, and the HTTP contract tests in
`rust/api/tests/replication.rs` (a mock agent stands in for the streams):

| Test | Verifies |
| --- | --- |
| `invalid_pairs_and_missing_datasets_are_refused` | FR-REP-02 (identical/nested pairs, missing source/destination) |
| `send_needs_the_agent_and_valid_input` | FR-REP-02 (503 without agent, invalid path/snapshot, retention bound) |
| `a_full_replication_job_snapshots_streams_and_finishes` | FR-REP-01/03/06 (202 job, scheduler-owned snapshot, streamed full receive, result shape) |
| `a_common_guid_makes_the_send_incremental` | FR-REP-03 (GUID base, no new snapshot for a supplied one) |
| `a_destination_that_already_has_the_target_is_up_to_date` | FR-REP-03/04 (GUID no-op receive) |
| `a_full_send_refuses_foreign_snapshots_and_child_datasets` | FR-REP-04 (a user snapshot or child dataset blocks a full overwrite) |
| `retention_destroys_only_replication_owned_snapshots` | FR-REP-05 (prunes its own prefix, never a user snapshot) |
| `a_second_job_for_the_destination_conflicts_and_cancels` | FR-REP-01/06 (409 conflict, cancel, finished-cancel 409) |
| `jobs_are_listed_and_unknown_ids_are_404` | FR-REP-01 (list, 404) |
| `planner_matches_by_guid_not_name`, `plan_uses_the_newest_common_guid` | FR-REP-03 (GUID matching and ordering) |
| `send_command_line_recursive_replication_stream` | FR-REP-03 (`zfs send -r`, incremental `-i`, no flag injection) |
| `snapshot_listing_is_recursive_only_when_requested` | FR-REP-03 (shallow snapshot listing for GUID base selection) |
| `encryption_plan_*` (unit) | FR-ENC-07 (raw-new vs incremental, destination parent, dedicated root, inheritance, one encryption root for recursive) |
| `an_encrypted_source_is_refused_before_streaming_without_a_key_client` | FR-ENC-07 (fail closed with `503` before any send/receive when key custody is unavailable) |
| `a_plain_source_never_replicates_into_an_encrypted_destination`, `a_recursive_encrypted_source_with_two_roots_is_refused`, `encryption_plan_refuses_a_recursive_plain_send_over_an_encrypted_child` | FR-ENC-07 (chains are never mixed; recursive raw needs one root; a plain tree with an encrypted descendant is refused) |
| `a_raw_new_job_writes_the_replica_key_and_loads_it_before_mounting` | FR-ENC-07 (source key Secret → replica Secret → `raw=true` receive with the same key in the unlock header) |
| `a_raw_new_destination_with_an_existing_key_secret_is_refused` | FR-ENC-07 (a foreign replica Secret with a different key is 409 and no stream starts) |
| `a_matching_leftover_replica_secret_is_reused` | FR-ENC-07 (a matching leftover Secret is reused, so cancel/restart cannot deadlock the pair) |
| `a_recursive_plain_source_never_streams_an_encrypted_volume`, `a_raw_tree_with_a_foreign_volume_root_is_refused` | FR-ENC-07 (zvol descendants: plaintext refusal under a plain source, one-root rule under a raw source) |
| `an_older_agent_volume_listing_still_fails_closed` | FR-ENC-07 (a zvol listing without encryption columns falls back to the status route, so an older agent still refuses a plaintext send) |
Cloud backup (`FR-REP-11/12/13`) is verified by pure policy/format/job tests
and the committed MinIO drill (`scripts/drill-cloud-backup.sh`, operator-run;
there is no live cloud drill in CI):

| Test | Verifies |
| --- | --- |
| `cloud::net::tests::public_https_on_443_is_allowed_and_other_ports_are_not`, `metadata_loopback_cgnat_and_ula_are_always_refused`, `private_addresses_need_an_exact_cidr_and_port_match`, `the_node_ip_and_cluster_cidrs_win_over_a_broad_allowlist`, `public_hosts_can_never_use_plaintext_http`, `endpoint_parsing_rejects_credentials_paths_and_bad_schemes` | FR-REP-12 (connect-time address policy, port scoping, blocked CIDRs/node IP, SSRF parser) |
| `cloud::store::tests::the_key_layout_is_the_documented_lineage_link_path`, `select_links_returns_the_guid_walk_oldest_first` | FR-REP-12 (object layout and signed GUID walk) |
| `cloud::store::tests::the_ledger_round_trips_and_only_authorizes_the_same_generation`, `a_torn_final_ledger_line_is_tolerated`, `resume_requires_the_same_snapshots_guids_and_raw_flag` | FR-REP-12 (append-only resume ledger, torn tail, snapshot/GUID gating) |
| `cloud::store::tests::the_sequence_seeds_from_the_bucket_when_the_anchor_is_absent`, `an_explicit_older_chain_skips_the_withholding_guard` | FR-REP-12/13 (monotonic sequence after a re-created destination; explicit older chain) |
| `cloud::store::tests::retention_keeps_whole_newest_lineages_and_deletes_newest_link_first`, `retention_never_deletes_the_current_lineage`, `retention_only_deletes_a_lineage_with_a_newer_full` | FR-REP-13 (whole-lineage retention, newest-link-first, current-lineage/full protection) |
| `cloud::restore::tests::the_preflight_reports_every_missing_and_bad_index`, `the_key_hex_is_strict`, `a_failed_cleanup_keeps_the_key_only_when_the_dataset_is_provably_absent`, `keep_partial_only_notes_fully_applied_links` | FR-REP-13 (LIST preflight, key format, post-destroy key decision, keepPartial wording) |
| `cloud::send::tests::the_manifest_preflight_refuses_a_stream_above_the_cap`, `a_base_inside_the_lineage_is_used_until_full_every_or_size`, `the_newest_local_guid_that_is_published_is_the_base`, `force_full_discards_an_interrupted_resume`, `the_new_snapshot_guid_comes_from_the_post_create_listing` | FR-REP-11/13 (caps, fullEvery, GUID base, forceFull, post-create GUID) |
| `cloud::jobs::tests::a_second_send_for_the_same_pair_is_refused_but_a_different_pair_is_not`, `a_second_restore_into_the_same_dataset_is_refused`, `cancel_is_final_and_unknown_ids_are_reported_separately`, `the_list_puts_running_jobs_first_and_caps_history` | FR-REP-11 (exclusions, cooperative cancel/final 409, running-first history) |
| `cloud::tests::cloud_manifests_are_domain_separated_from_buddy`, `the_response_view_never_carries_a_secret_or_its_name`, `the_secret_data_reader_decodes_base64_and_string_data`, `bug_an_empty_key_is_refused_before_building_the_client` | FR-REP-11/12 (NCLOUD1 domain separation, redaction, empty-static-key refusal) |
| `cloud::schedules::tests::per_destination_results_record_the_category`, `duplicate_destinations_are_collapsed`, `the_on_disk_shape_uses_the_api_field_names`, `server::config_import::tests::a_reordered_or_repeated_cloud_destination_set_is_the_same_schedule` | FR-REP-13 (fan-out results, dedupe, schedule store shape, order-independent import) |
| `server::zfs::tests::a_running_cloud_send_blocks_destroying_its_source`, `server::system::tests::reboot_refuses_while_a_cloud_job_is_running` | FR-REP-13 (destroy/reboot conflict 409) |
| `buddy::store::tests::a_forced_full_never_deletes_the_oldest_full_first`, `an_endless_incremental_lineage_is_kept_whole`, `a_duplicate_full_starts_a_new_lineage`, `a_prune_deletes_the_manifest_before_the_chunks`, `server::buddy_send::tests::two_receivers_with_different_bases_both_survive`, `keep_n_prunes_only_old_unprotected_snapshots` | FR-BUD-09/20 (lineage retention, per-receiver snapshot protection) |
| `server::buddy_schedules::tests::a_full_is_forced_on_the_nth_send_and_the_counter_resets`, `an_old_schedule_file_loads_with_full_every_defaulting_to_30` | FR-BUD-15 (periodic forced full) |
| `server::system::tests::reboot_refuses_while_a_replication_job_is_running`, `upgrade_refuses_while_a_buddy_restore_is_running` | FR-UPD-09 (reboot/upgrade conflict 409) |
| `server::config_export::tests::export_shape_uses_an_allow_list_and_deterministic_arrays`, `secret_material_is_never_exported` | FR-CFG-01/03 (cloud sections and no credential/Secret-name export) |

Dataset encryption is verified by the pure planners, key-custody tests and
the agent's command/keyfile tests (FR-ENC-05/08/10 are implemented; FR-ENC-08
raw Buddy sends default `raw: true` in `server/buddy_send.rs`; migration
tooling FR-ENC-01 in `docs/dataset-encryption.md` remains future work):

| Test | Verifies |
| --- | --- |
| `dataset_encryption::tests::a_locked_dataset_matches_its_mountpoint_and_descendants_only`, `a_nested_encryption_root_wins_over_its_parent`, `a_locked_dataset_without_a_mountpoint_uses_the_platform_convention`, `locked_datasets_lists_only_locked_encrypted_roots`, `a_path_outside_any_dataset_is_never_locked` (`naslos_api::dataset_encryption`) | FR-ENC-09 (component-boundary locked-path detection, deepest nested root, empty-mountpoint fallback, banner list) |
| `shares::tests::a_share_on_a_locked_dataset_is_skipped_and_restored_on_unlock`, `a_share_below_a_locked_dataset_is_skipped_and_prefix_siblings_are_not`, `a_locked_share_is_not_counted_as_applied`, `a_failed_read_withdraws_only_shares_under_a_known_encrypted_dataset`, `a_cold_start_read_failure_withdraws_every_share`, `a_failed_push_keeps_the_apply_pending_until_acknowledged` (`naslos_api::shares`), `share_apply_failure::a_later_dataset_read_failure_withdraws_shares_under_encrypted_datasets` | FR-ENC-09 (share reconcile skips a locked/…-beneath path in both renderers, prefix sibling is unaffected, unlock restores it; a read failure withdraws shares under a known-encrypted dataset, cold start withdraws all, and a failed push stays pending until acknowledged) |
| `apps::dataset_layout_tests::an_attachment_on_a_locked_dataset_is_refused`, `an_attachment_on_an_unlocked_or_plain_dataset_is_allowed`, `an_attachment_below_a_locked_dataset_is_refused_but_a_prefix_sibling_is_not` (`naslos_api::apps`) | FR-ENC-09 (app attach preflight refuses a locked path, allows unlocked/plain, boundary-aware) |
| `naslos_agent::zfs::encryption::tests::planner_matches_shared_fixture`, `naslos_api::dataset_encryption::tests::planner_matches_shared_fixture` | FR-ENC-01/02 (algorithm and key-format allow-list, `keylocation` refusal, `copies=3`, `encryption=off` consistency; the shared fixture is the API/agent parity oracle) |
| `naslos_api::server::zfs::tests::encryption_options_accept_raw_keys_and_refuse_passphrases`, `naslos_agent::zfs::encryption::tests::raw_key_creation_is_accepted_and_passphrase_is_refused` | FR-ENC-02/05 (raw key creation accepted; passphrase create/unlock implemented on the dedicated route/stdin path) |
| `key_material_is_never_a_dataset_option` (both crates) | FR-ENC-02/03 (a `key`/`passphrase` field is rejected and its value is not echoed) |
| `generated_keys_are_32_bytes_and_redacted`, `secret_names_are_deterministic_and_dns_safe`, `key_secret_object_keeps_the_key_out_of_metadata`, `key_secret_parsing_refuses_mismatches_without_echoing_the_key` (`naslos_api::dataset_encryption`) | FR-ENC-03 (CSPRNG, Secret shape, deterministic names, no key in metadata/errors, redacted `Debug`) |
| `keyfiles_are_private_and_removed`, `keyfiles_never_replace_a_directory`, `raw_keys_must_be_exactly_32_bytes` (`naslos_agent::zfs::encryption`) | FR-ENC-03/06 (0600 tmpfs file, removal, path safety, key length) |
| `create_encrypted_dataset_never_puts_the_key_in_argv`, `create_rolls_back_a_dataset_that_did_not_verify`, `encrypted_create_requires_a_32_byte_key_and_never_runs_zfs`, `a_short_passphrase_is_refused_before_any_zfs_call` (`rust/agent/tests/zfs_encryption.rs`) | FR-ENC-02/03/06 (key never in argv, exact-dataset verification/rollback, refusal before `zfs`) |
| `unlock_loads_the_key_from_the_private_file_and_removes_it`, `unlock_is_idempotent`, `lock_is_refused_while_mounted`, `lock_refuses_a_mounted_child`, `lock_unloads_the_key_and_removes_the_keyfile`, `lock_is_idempotent` (`rust/agent/tests/zfs_encryption.rs`) | FR-ENC-04 (explicit unlock/lock, idempotence, mounted refusal, keyfile cleanup) |
| `encryption_status_route_reports_the_raw_properties`, `unlock_response_never_echoes_the_key` (`rust/agent/tests/http_contract.rs`) | FR-ENC-03/04 (agent status contract and no key in a response) |
| `a_raw_receive_unlock_key_is_validated_before_any_stream` (`rust/agent/tests/http_contract.rs`) | FR-ENC-07 (the receive key header requires `raw=true`, is exactly 32 hex bytes, and never mixes with `-F`) |
| `docs/dataset-encryption.md` | FR-ENC-11 (threat model and the key-custody decision) |

Dynamic DNS and the provider registry are verified by
`rust/api/src/providers.rs`, `rust/api/src/ddns.rs` and
`rust/api/src/certs.rs`:

| Test | Verifies |
| --- | --- |
| `TestLoadBuiltins`, `TestOverrideReplacesBuiltinAndSkipsInvalid` | FR-DNS-01 (YAML providers, override merge, invalid file skipped and recorded) |
| `TestOVHSolverShape`, `TestSolverMissingConfigIsAnError` | FR-DNS-01/05 (solver rendering and substitution) |
| `TestSpecOVH`, `TestSpecCloudflareSolverShape`, `TestSpecRFC2136SolverShape`, `TestSpecPassthroughIsUnchanged` | FR-APP-13, FR-DNS-05 (OVH supported; existing solvers byte-identical) |
| `apps::value_schema_tests::pool_storage_class_is_safe_and_case_aware`, `persistence_storage_class_covers_top_level_and_nested` | FR-APP-21 (pool StorageClass naming and persistence overrides) |
| `apps::tests::update_available_compares_versions`, `apps::tests::enrich_view_uses_catalog_and_live_version`, `apps::tests::enrich_view_reports_image_drift_separately_from_a_chart_update` | FR-APP-22 (update signal, catalog identity, orphan/empty rules) |
| `images::tests::*`, `apps::tests::image_pull_patch_targets_only_the_drifted_container` | FR-APP-27 (reference parsing, index/platform digest matching, realm validation, digest cache, targeted re-pull patch) |
| `app_usage::tests::*` | FR-APP-22 (summary parsing, rate baselines, pod→app attribution, aggregation) |
| `shares::acl::tests::*` | FR-ACL-01/02 (fixed preset allow-list, POSIX mode/entry mapping, no world-write, owner/group/other resolution, service-account lockout refusal) |
| `agent shares::acl::tests::acltype_*`, `rollback_instructions_*`, `rust/agent/tests/shares.rs::*dataset_acltype*`, `rust/api/tests/share_acl.rs::acl_type_*` | FR-ACL-08 (per-dataset ACL type, explicit `posix`/`off` migration with a rollback snapshot, serve/attach refusal, argv-only `zfs`) |
| `rust/api/tests/share_acl.rs::a_dry_run_previews_the_mode_and_entries_without_a_write`, `...a_dry_run_refuses_what_the_write_would_refuse`, `...a_dry_run_keeps_the_live_setuid_setgid_and_sticky_bits`, `...acl_type_migration_sends_the_snapshot_and_records_an_audit_entry` | FR-ACL-09 (dry-run applies nothing, refuses the write's pre-checks, keeps special bits; ACL writes and migrations are audited) |
| `rust/api/tests/folders.rs::*` | FR-EASY-05/06/07 (transactional folder create rollback at every step boundary with pre-existing resources untouched, failed-rollback `leftBehind` reporting + `folders.rollback.failed` audit, list classification, typed-confirmation delete and reused share/dataset guards, admin-only RBAC and audits) |
| `apps::dataset_layout_tests::*` | FR-APP-20 (selection normalisation, one claim/hostPath entry per dataset, client value stripping, chart support scan) |
| `apps::resource_quantity_tests::*` | FR-APP-25 (flat and per-component resources, quantity grammar, non-quantity types, unrelated keys) |
| `apps::lifecycle_hardening_tests::*` | FR-APP-28/30/31 (nested pointer redaction, no-catalog fail-closed, persisted pointers, nested null restore, transactional store, field-wise exposure, orphan label sweep) |
| `catalog::tests::an_app_is_pinned_to_its_exact_source_and_channel`, `an_explicit_channel_is_not_swapped_for_prod` | FR-APP-29 (source/channel pinning for installed apps and updates) |
| `chartsrepo::tests::a_chart_snapshot_is_a_private_copy`, `the_official_source_name_cannot_be_taken_over`, `source_urls_reject_embedded_credentials` | FR-APP-29/31 (private chart snapshot, reserved official source, no URL credentials, redacted lastError) |
| `helm::tests::split_chart_name_and_version` | FR-APP-31 (trailing semver with prerelease/build suffixes) |
| `images::tests::rejects_private_registry_hosts` | FR-APP-31 (registry SSRF: IP literals/private/single-label hosts refused) |
| `TestManagerUpdateSkipsUnchangedAndHidesSecrets`, `TestDdnsNeverReturnsCredentialValues` | FR-DNS-02/03/06 (skip-when-unchanged, force-run, no credential values) |
| `TestManagerRecordsCredentialErrors`, `TestDetectIPValidatesResponse` | FR-DNS-03 (errors recorded, IP response validated) |
| `TestOVHDriverUpdate`, `TestCloudflareDriverCreateAndUpdate`, `TestHTTPDriverRendersAndAuthenticates` | FR-DNS-01 (drivers: URL/method/body/signature/auth) |
| `TestHTTPDriverRejectsNonPublicTargets` | FR-DNS-07 (SSRF guard) |
| `migration_copies_an_apps_secret_without_a_keys_copy`, `migration_keeps_an_operator_secret_in_the_apps_namespace`, `migration_deletes_a_managed_apps_leftover_when_the_keys_copy_exists`, `migration_never_touches_an_operator_secret_beside_a_keys_copy`, `migration_is_idempotent_after_a_verified_copy`, `verify_accepts_an_exact_copy_and_rejects_a_diff_or_missing_key`, `only_the_managed_label_counts_as_naslos_created` (`ddns::tests`) | FR-DNS-04 (key-custody namespace, managed-label delete guard, idempotent verified migration, no values in logs) |
| `a_managed_secret_is_copied_verified_and_the_apps_copy_removed`, `an_operator_secret_is_copied_but_never_deleted`, `a_keys_copy_wins_and_a_managed_apps_leftover_is_removed`, `a_second_run_is_a_no_op`, `a_partial_keys_copy_keeps_the_complete_apps_copy`, `a_rotated_value_retires_the_stale_apps_copy`, `a_binary_value_is_copied_byte_for_byte`, `deleting_an_entry_still_cleans_the_apps_namespace_after_a_keys_error` (`rust/api/tests/ddns_credentials.rs`) | FR-DNS-04 (the migration's IO: create-only copy, byte-exact copy, a partial copy never retires the complete source while a newer rotated copy does, operator Secret untouched and unlabelled, both copies attempted on delete) |
| `a_partial_keys_copy_does_not_supersede_a_complete_apps_copy`, `a_rotated_value_still_counts_as_covered`, `a_copy_preserves_non_utf8_bytes_exactly`, `raw_data_folds_string_data_the_way_the_api_server_does` (`ddns::tests`) | FR-DNS-04 (the delete guard requires a missing key, not a differing value, to block; the copy keeps raw bytes) |
| `helm lint` + `scripts/audit.sh` DDNS assertions | FR-DNS-03/04 (env wired, egress port-scoped, no release-namespace Secret access) |
| `naslos_vmd::model::tests::*` | FR-VMT-02/04/12 (name/range/enum/cloud-init/secure-boot validation, LAN `nic`/forward validation, bridge-name grammar, legacy-record defaults, library traversal guards) |
| `naslos_vmd::args::tests::*` (golden argv) | FR-VMT-02/04/05/12 (SEC-1: the exact QEMU command line is a pinned, reviewable diff; Secure Boot pins the secboot pair, SMM and secure pflash; LAN pins the bridge netdev, helper path, allow-list and stable MAC; NAT is regression-pinned) |
| `naslos_vmd::capabilities::tests::*` | FR-VMT-01/04a/12 (Secure Boot availability is reported, never inferred from a plain UEFI pair; bridge allow-list ∩ sysfs ∩ `bridge.conf`, `lanReady` gating and the tun probe) |
| `naslos_vmd::qmp::tests::*`, `naslos_vmd::supervisor::tests::*` | FR-VMT-04/10/11 (QMP round-trip incl. event skipping, reconcile invariants, force-stop guards, VNC tunnel display range; LAN config-push/start bridge guard fails closed, bridge argv + stable MAC) |
| `naslos_vmd::server::tests::*` (VNC tunnel, LAN config push) | FR-VMT-04/08/11 (authenticated tunnel proxies bytes to the loopback display port, out-of-range port refused; LAN config push refused `409` naming configured bridges) |
| `naslos_vmd::images::tests::*` | FR-VMT-07 (SSRF guard covers mapped/ULA addresses, scheme allowlist, upload name guards, redirect resolution) |
| `naslos_vmd::cloudinit::tests::*` | FR-VMT-06 (no password fields, pwauth disabled, instance-id tracks the seed) |
| `naslos_api::virt::tests::*`, `naslos_api::server::virt::tests::*`, `naslos_api::vmd::tests::*` | FR-VMT-03/04/04a/09/10/12 (store round-trip + revalidation, legacy records default `secureBoot` off / `nat` with no `nic`, `nic` round-trip and switch-to-`nat` clears it, boot render marks autostart VMs, views survive a dead supervisor, credentials stay out of payloads; capabilities proxy additive parse; LAN create/update fail-closed `503` when capabilities are unreachable and `409` naming configured bridges; delete/restore confirm and fail-closed checks, immutable disk/pool fields, per-VM lifecycle locks, console origin/audit refusals) |
| `contract.rs` virt tests (fail-closed shapes, octet-stream scoped to the upload route only, console origin/auth) | FR-VMT-08/11 |
| `ui/tests/vms.spec.ts` (capability-skip) | FR-VMT-01/04a (banner on KVM-less nodes, list contract incl. `bridges`/`lanReady`, preflight 409 on a stopped VM) |
| `ui/tests/vms-lan.spec.ts` (mocked) | FR-VMT-04/04a (LAN disabled with the reason when `lanReady` is false, create/edit bridge picker + guest MAC, forwards hidden/rejected in LAN, mode-switch restart warning, `LAN via <bridge>` + MAC in list/detail) |

NVMe-oF TCP is not implemented (spike only); every `FR-NVME` requirement is
**[OPEN]**. The planned validation items are defined in
[nvmeof.md](nvmeof.md#13-validation-plan):

| Validation | Verifies |
| --- | --- |
| `T-NVME-01` — stock-module/configfs capability probe on a scratch Talos node | FR-NVME-01 |
| `T-NVME-02` — zvol create/export/connect/I/O; mounted and busy zvol refusals | FR-NVME-02/06 |
| `T-NVME-03` — host-NQN allowlist, discovery filtering, CHAP positive/negative, secret redaction | FR-NVME-04 |
| `T-NVME-04` — supervisor crash/adopt/idempotent reconcile; kernel data plane survives | FR-NVME-03 |
| `T-NVME-05` — listener address/port exposure, host-firewall restriction, network-change rebind | FR-NVME-05/07 |
| `T-NVME-06` — cable pull, reboot, pool full, delete/resize/rollback refusals, CHAP rotation | FR-NVME-06/07 |
| `T-NVME-07` — fio matrix including ≥8 MiB I/O and MDTS behavior | FR-NVME-08 |
| `T-NVME-08` — Talos/chart upgrade, feature disable/re-enable, data retention | FR-NVME-09 |
| `T-NVME-09` — install-path render (`make -n install-vm`, `helm template`, machine-config overlay) | FR-NVME-05/09 |
| `T-NVME-10` — security review checklist and threat-model sign-off | FR-NVME-01/03/04/10 |

Historical verification (2026-09-14, retired .96 VM, through its UI NodePort —
that listener was removed on 2026-09-19, and the same checks now run through the
ingress): peer → nginx → API, with the chart's `buddy` values enabled:

| Check | Verifies |
| --- | --- |
| `zfs create test/naslos-buddy`, `chown 65532:65532` (API runs as distroless nonroot), helm upgrade | SEC-8, the dataset is the only read-write host path |
| `df -h` on the receive mount path from a *fresh* pod | SEC-8, positive and negative: it found that a dataset created from inside a pod is mounted only in that pod's namespace, so the API's hostPath bound the parent dataset (`test`), not `test/naslos-buddy` — detection is now a documented deployment step |
| `buddyctl enroll --token …` then a second enrollment with the same token → 403 | FR-BUD-03 (single-use bootstrap) |
| `buddyctl push --dir` 3 MiB → 4 chunks; `buddyctl status`/`backups` show free space, stored bytes and last backup | FR-BUD-07, the nginx `client_max_body_size` path |
| `find` + `grep` in the store: only `chunk-*.enc` (1 MiB + 36 B, mode 0600) and the signed manifest; the plaintext needle is absent | FR-BUD-02 (zero-knowledge receiver) |
| `buddyctl restore --dir` + `diff -r` + `md5sum` | FR-BUD-06 (byte-identical restore) |
| 128 MiB push killed with `timeout -s KILL 1`, then `--resume` → 15 already present, 114 uploaded, full verify-only restore clean | FR-BUD-05 |
| one byte flipped in a stored chunk → restore fails with `cipher: message authentication failed` | FR-BUD-10 |
| `curl` without headers → 401; a second identity's key → 401 `unknown key`; push outside the key's scope → 403 | FR-BUD-03/08/10 |
| `buddyctl prune --keep 1` → storage drops by the pruned chain; remaining chain still restores | FR-BUD-09 |
| `GET /api/buddy/peers` without the proxy identity → 401, with `Remote-User` → 200 and the peer list | SEC-7 |
| `TestOwnerRoutesRequireAuth` walks every owner path with no headers, with a forged `Remote-User`, and with a wrong secret → 401 each | SEC-10 |
| `TestPublicRoutesStayPublic` (`/api/health`, `/api/ready`, and the peer API answering its own JSON 401) | SEC-10 (explicit allow-list) |
| `TestRequireAuthFailsClosedWithoutAConfiguredSecret` (no secret → nothing is authorized) | SEC-10 |
| `TestRequireAuth` on the agent: `/health` public, every `/api/v1/*` behind `Authorization: Bearer`, wrong/missing/partial token → 401 | SEC-11 |
| `TestNoncesSurviveARestart`, `TestNonceFileIsCompacted`, `TestPersistNoncesWithoutAPathStaysInMemory` | SEC-14 |
| `TestSequenceFollowsTheGuidIndex`, `TestSequenceRefusesWhenTheBaseIsGone`, `TestChainsListingIsCapped`, `TestRestoreSequenceFallsBackToTheListing` | FR-BUD-14, NAS-021 (bounded walks) |
| Agent refusal tests (`TestCreatePoolRefusals…`, `TestCreatePoolRefusesBadDisks`, `TestPoolSinksRefuseInvalidNames`, `TestSnapshotRefusesInvalidArguments`, `TestScrubRefusesInvalidPoolNames`, `TestDestroySnapshotRefusesInvalidArguments`) assert no command ran at all | SEC-9/SEC-11 |
| `TestOwnerRoutesRequireAuth` (every owner path, with and without a forged `Remote-User`) → 401; `TestOwnerRoutesPassWithTheProxySecret` → reaches the handler; no opt-out exists | SEC-10 |
| `POST /api/buddy/send` → `202 {jobId}`; `GET /api/buddy/jobs/{id}` reaches `succeeded` with the sync-era result fields | FR-BUD-16 (async jobs) |
| second send for the same (receiver, source) or dataset while running → 409; `DELETE` mid-send → `cancelled`, resume state kept, retry `resumed: true` | FR-BUD-16 |
| schedule due → job runs, `lastResult: ok`, `pruneKeep` keeps the restorable sequence, one `backup_success` ntfy post | FR-BUD-15 |
| schedule against a dead receiver → job `failed`, `lastResult: failed`, one `backup_failure` ntfy post | FR-BUD-15 |
| `ui/tests/backups.spec.ts` — identity card, schedule create/delete, receiver free space, manual send to `succeeded` | FR-BUD-16 |

Rust verification: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`
and `cargo test` in `rust/` (agent and API). `npm run check` in `ui/` with 0 errors.

RBAC and the audit log (FR-RBAC, FR-AUD) now have an executable suite in
`rust/api/src/rbac.rs`, `rust/api/src/audit.rs` and
`rust/api/src/server/mod.rs`:

| Shipped test | Verifies |
| --- | --- |
| `role_precedence_is_admin_operator_readonly`, `role_mapping_ignores_untrusted_identity_sources`, `naslos_users_stays_baseline`, `role_hierarchy_is_monotonic` | FR-RBAC-01/02/10 |
| `every_route_declares_a_minimum_role`, `unclassified_route_falls_into_the_admin_bucket`, `literal_routes_win_over_parameterized_patterns` | FR-RBAC-03/04/10 |
| `operator_and_readonly_groups_are_denied_on_owner_routes`, `every_owner_route_is_403_for_non_admins`, `admin_requests_are_not_blocked_by_the_auth_layers` | FR-RBAC-05/06/08 |
| `forged_identity_cannot_bypass_the_public_auth_layers`, `internal_router_answers_with_a_synthetic_identity_and_hides_public_routes` | FR-RBAC-03/07 |
| `record_shape_and_chain`, `survives_restart_and_appends`, `request_ids_are_validated`, `query_filters_actor_action_and_outcome` | FR-AUD-01/02/04 |
| `chain_detects_edited_and_deleted_records`, `truncating_the_active_tail_fails_verification`, `a_missing_checkpoint_fails_verification`, `redacts_canary_secrets_in_params`, `request_ids_are_echoed_and_audit_redacts_the_request_surface` | FR-AUD-05/06 |
| `audit_records_a_mutation_and_refuses_after_degrade`, `degraded_log_refuses_begin`, `mcp_mutations_fail_closed_when_audit_is_degraded` | FR-AUD-03/08 |
| `retention_prunes_only_sealed_segments_and_records_it` | FR-AUD-07 |
| `audit_routes_are_admin_only_and_the_read_is_audited`, `the_export_limit_honours_the_documented_maximum`, `export_returns_more_than_the_query_limit` | FR-AUD-09 |
| `mcp_read_calls_are_audited_without_arguments`, `refused_mcp_calls_are_audited_without_arguments` | FR-AUD-10 (MCP) |

Still open: Authelia admission and 2FA for the new groups (FR-RBAC-09), MCP
scope-to-route-role parity after route delegation (FR-RBAC-07), terminal/VNC
and Buddy peer session records plus background/system actors (FR-AUD-03/10),
and the UI role-aware controls/audit viewer (`ui/tests/rbac.spec.ts`,
`ui/tests/audit.spec.ts`).

LDAP resilience (FR-IDN-11/12) is covered by
`rust/identity/src/lib.rs` (lazy client and retry-after-failure cases) plus this
live drill:

1. `kubectl -n naslos scale sts naslos-openldap --replicas=0`
2. `kubectl -n naslos rollout restart deploy/naslos-api` (the restart race)
3. `/api/groups` → `503` naming the cause; `/api/ready` → `ldap:down` but
   `200`; `/` and `/api/metrics` → `200`
4. `kubectl -n naslos scale sts naslos-openldap --replicas=1`
5. `/api/groups` → `200` **with the same API pod, 0 restarts**

Installer provisioning (FR-INSTALL) is verified here by the install-pack build
and checksum gate (`scripts/audit.sh` → `check_install_pack`), `helm lint` of
`values-installer.yaml`, the machine-config template's
`render-installer-template.sh --check` tripwire against `cilium.yaml`, and the
released-pack digest pinning (FR-INSTALL-13: `check_image_digest_render` proves
the chart renders `repository@sha256:…`, `check_pack_digest_pinning` proves the
pack build pins all 9 chart images, records them in `metadata.json.images`, and fails
closed on a missing image). The engine-side steps are verified end to end from
`Naslos-Installer`: boot the ISO
from the pack's URL, run `naslos-install` headless, then check node Ready, pods
Running, admin login at `https://<domain>/authelia` with an installer-displayed
TOTP code, SMB login with the same password, and a recovery ZIP that restores a
working `talosctl`/`kubectl` context. **[OPEN until Naslos-Installer ships]**

Conformance rule: any PR that changes a MUST in this spec MUST update the
corresponding test in the same PR.

---

## 8. Versioning & conformance

- **VER-1** — The spec version matches the product version in `charts/naslos`
  values (`0.10.0` at time of writing; the 1.0.0 bump follows the candidate
  drills and soak in [1.0.0-candidate.md](1.0.0-candidate.md)).
- **VER-2** — Deployed images carry build suffixes (`naslos-api:0.1.0-r10`,
  `naslos-ui:0.1.0-r11`) because the registry reuses tags with
  `imagePullPolicy: IfNotPresent`; each deploy MUST retag to a fresh suffix
  and `kubectl set image` (container names are `api` and `ui`). Where a digest is
  configured (`<component>.image.digest`, `make image-digests` prints them) the
  chart renders `repository@sha256:…` instead, which is immutable: a pinned
  release MUST NOT also rely on a tag, and a component with no digest keeps the
  retag rule above.
- **VER-3** — API additions SHOULD be backward compatible; breaking changes
  to §4/§5 contracts require a minor version bump and an update to
  `docs/api.md`.
- **VER-4** — Known gaps are tracked as **[OPEN]** requirements here and in
  `AI_Handoff.md`/`docs/AUDIT-2026-09-19-REPORT.md`; a release MUST NOT claim
  conformance to an [OPEN] requirement.
- **VER-5** — The **1.0** release MUST NOT be cut until every exit criterion
  below holds; each is a gate, not a target. (a) All ten P0 items are done:
  API-owned node settings (the Buddy receive store survives a web upgrade);
  disk replace/offline/online/attach/detach with a resilver UI; opt-in
  per-pool hot-spare auto-activation; pool-capacity/quota/scrub and
  job-failure alerts; scheduled SMART self-tests; a network NUT UPS client
  with graceful shutdown; dataset property edit plus snapshot/rollback/clone;
  self-service password change with an Authelia SMTP notifier and admin-lockout
  recovery; FR-ENC-09 locked-path preflight; and scheduled config backup with a
  disaster-recovery drill. (b) No `[OPEN]` MUST remains in the storage,
  identity or backup sections (§3.1 `FR-STO`/`FR-DHK`/`FR-ENC`/`FR-NVME`/
  `FR-ZVOL`/`FR-REP`/`FR-QUO`, §3.2 `FR-IDN`/`FR-EXT`, §3.8 `FR-BUD`): every
  MUST there is either implemented or explicitly re-scoped from MUST to
  SHOULD/MAY in place with a written rationale. An `[OPEN]` MUST is not
  satisfied by moving it to another section. (c) The Playwright suite from
  `AGENTS.md` is green on the production profile with no skip standing in for a
  missing setup (a `test.skip` is acceptable only for a documented,
  deliberately-unconfigured feature; a skip that hides an install or fixture
  gap is a failure). (d) An **N-1→N web-upgrade drill** passes on an
  installer-profile node: start at the previous `vX.Y.Z` pack, upgrade to the
  release candidate through the ordinary web-upgrade path (FR-UPD/FR-INSTALL),
  and verify node Ready, pods Running, admin login at `/authelia`, SMB login,
  and a clean rollback when the candidate is rejected. (e) The node completes a
  **7-day soak** on the release candidate with no crash-loop, no unexplained pod
  restart, and no data-loss or identity error in the audit log for the soak
  window. This is a release-process gate (verified by review and the release
  checklist, not a Rust test), so it has no `T-`/test row of its own; each
  criterion names the artifact that proves it.

---