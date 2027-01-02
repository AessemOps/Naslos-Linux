# Naslos API

Two HTTP APIs exist:

| API | Base | Runs as | Port |
| --- | --- | --- | --- |
| `naslos-api` | `/api/...` | Deployment in `naslos` namespace | 8080 (ClusterIP) |
| `naslos-agent` | `/api/v1/...` | DaemonSet on every node (hostNetwork, `naslos-privileged`) | 9090 |

The web UI is served by the separate `naslos-ui` SvelteKit deployment (static
files behind nginx); the IngressRoute routes the SPA to `naslos-ui` and lets
its relative `/api/*` calls reach the API on the same origin.

## Common behaviors

- All routes respond with JSON (`Content-Type: application/json`) unless noted.
- Error payload shape:
  ```json
  { "error": "message" }
  ```
- Unsupported methods return `405` and unknown paths `404`, both with the JSON
  error shape. Unknown `/api/*` paths stay behind the auth gate (401 without
  the proxy identity) so route existence is not leaked.
- `GET /api/ready` always answers `200` (LDAP being down must not take the
  dashboard down) and reports the measured state:
  `{"status":"ok","ldap":"up"|"down","audit":"ok"|"degraded"}`. A degraded
  audit log leaves reads working but refuses every unsafe `/api` request.
- Authentication **is** enforced: the API is only reachable through Traefik's
  `proxy-identity` middleware, and `rust/api/src/auth.rs` independently requires the
  shared proxy secret plus a `Remote-User` header from the Traefik pod CIDR
  (see [identity-sso.md](identity-sso.md#header-trust)). The API refuses to start
  without the secret, so a request that bypasses Traefik cannot authenticate.

### Authorization roles

Roles are derived per request from the trusted `Remote-Groups` header:
`naslos_admins` → admin, else `naslos_operators` → operator, else
`naslos_readonly` → read-only, else the `naslos_users` authenticated baseline.
One `require_role` middleware after `require_auth` enforces the authoritative
`(method, path)` table in `rust/api/src/rbac.rs`; an unclassified route or
method is admin. Phase 2 is behavior-preserving: every owner route below is
**admin**, so `naslos_admins` keeps its full surface and every other group
still receives `403` on owner routes. Operator/read-only delegation, the
Authelia admission change and the role-aware UI are tracked in
[rbac-audit.md](rbac-audit.md) and spec `FR-RBAC`. Public `/api/health`,
`/api/ready` and the Ed25519-authenticated `/api/buddy/v1/*` peer routes are
outside the role gate.

Every authenticated response carries `X-Request-ID` (a validated client value
or a generated one). It is correlation only, never authorization.

### Audit log

Every unsafe `/api` request (including a denied one), MCP `tools/call`, and a
read of the audit API itself writes a durable record to the append-only log
before/after the handler (`docs/rbac-audit.md` §7). Records never contain
bodies, query strings, cookies, authorization headers, tokens, hashes or
credentials. If the begin record cannot be written the request is refused with
`503 {"error":"audit unavailable: …"}` and the handler does not run; if the end
record fails the API marks audit degraded and answers `503
{"error":"audit_write_failed: …; the action may have been applied"}`. A
degraded log refuses every later unsafe request until repaired.

## naslos-api routes

### Health & auth

| Method | Path | Description |
| --- | --- | --- |
| GET | `/api/health` | Liveness probe; always `{"status":"ok"}` and bypassed by Authelia |
| GET | `/api/auth/me` | Current user from `Remote-*` headers (username, groups, email, displayName) |

### Users

| Method | Path | Description |
| --- | --- | --- |
| GET | `/api/users` | List all users (uid, displayName, firstName, lastName, email, enabled, groups) |
| POST | `/api/users` | Create user: `{uid, displayName, firstName, lastName, email, password, groups[]}` |
| GET | `/api/users/{uid}` | User detail |
| PUT | `/api/users/{uid}` | Update user attributes (`displayName`, `firstName`, `lastName`, `email`) |
| DELETE | `/api/users/{uid}` | Delete user (also removes SMB password entry) |
| POST | `/api/users/{uid}/password` | Change password: `{password}` — syncs LDAP + Samba NT hash |
| POST | `/api/users/{uid}/enable` | Enable account (`shadowExpire = -1`) |
| POST | `/api/users/{uid}/disable` | Disable account (`shadowExpire = 1`) |

**Notes:**
- `uid` is case-insensitive and auto-normalized to lowercase.
- On creation, `uidNumber` is derived from a hash of the uid; all users get `gidNumber=10000`.
- `enabled` is derived from `shadowExpire`: `-1` or unset = enabled; `0` = expired/disabled; `1` = disabled.
  Authelia's LDAP `users_filter` excludes `shadowExpire=1`, so a disabled account cannot start a new
  SSO session (an existing session lasts until its normal expiry/inactivity limit).
- An empty `groups` array is returned on success (never `null`) to prevent UI freezes.

### Account (self-service)

| Method | Path | Description |
| --- | --- | --- |
| PUT | `/api/account/password` | Change the caller's own password: `{currentPassword, newPassword}`. The uid is taken from `Remote-User`; a `uid` in the body is ignored. Verifies the current password with an LDAP bind as the user, then updates LDAP + the Samba NT hash (FR-IDN-19). Reachable by `naslos_users` (baseline), audited as an unsafe `PUT`. |
| GET | `/api/account/preferences` | The caller's effective interface mode: `{mode: "easy"\|"advanced", defaultMode, explicit}` (FR-EASY-03). Keyed by the uid from `Remote-User`; unset falls back to `setup.defaultMode`. Baseline (`naslos_users`). |
| PUT | `/api/account/preferences` | Set or clear only the caller's own mode. The body MUST be an object with a required `mode` field; the string value is trimmed and ASCII-lowercased before validation, so `{"mode":"EASY"}` and `{"mode":" default "}` are accepted as `easy` and `default`. After normalisation it MUST be one of `{"mode":"easy"\|"advanced"\|"default"\|null}` (`"default"` and `null` clear the preference and fall back to `setup.defaultMode`). Anything else — a missing `mode`, empty/invalid value, non-string/non-null, or body `uid` — is rejected (`400`). Baseline (`naslos_users`), audited as an unsafe `PUT` (`account.preferences.update`); a corrupt/newer preferences file or unloaded node-settings store refuses (`500`) without overwriting it. |

**Errors:** `400` for a missing field or a wrong current password (the latter
also counts toward the per-uid regulation), `429` with `Retry-After` after 3
failures inside 2 minutes (banned for 5 minutes; FR-IDN-20; the ban check and
the attempt it guards are serialised per uid, so a parallel burst cannot exceed
the retry budget), `503` when LDAP is
not configured, unreachable, or answers a bind result other than
`invalidCredentials` (49) — a `503` is never counted as a failed attempt.
Every attempt, including failures, appears in
the audit log through the normal middleware.

### Groups

| Method | Path | Description |
| --- | --- | --- |
| GET | `/api/groups` | List all groups (cn, description, members[]) |
| POST | `/api/groups` | Create group: `{cn, description}` — description is optional |
| GET | `/api/groups/{cn}` | Group detail |
| PUT | `/api/groups/{cn}` | Update group members: `{members: [uid, ...]}` |
| DELETE | `/api/groups/{cn}` | Delete group |

**Notes:**
- Groups use `groupOfNames` objectClass; a placeholder member (`cn=empty-members,ou=groups,...`) is added during creation to satisfy the schema's "at least one member" requirement, then filtered from API responses.
- The `description` attribute is optional and omitted from the LDAP add request when empty (OpenLDAP rejects empty string values).

### App catalog & installed apps

> Apps come from git-based chart repositories (official + admin-added) and
> install into `naslos-apps`. See [app-catalog.md](app-catalog.md).

| Method | Path | Description |
| --- | --- | --- |
| GET | `/api/catalog` | List catalog entries (summary incl. `source`, `channel`, `channels`, `iconUrl`) |
| GET | `/api/catalog/{name}` | Full entry incl. JSON Schema, `services`, `exposure` (incl. `level?` and the supported `levels` capability list `["local","private","public"]`, FR-NB-13), `chartPath`, `iconUrl` |
| GET | `/api/apps` | Installed-app records with live status (one `helm list` per app namespace, resolved concurrently) and URL, plus `displayName`, `icon`, `iconUrl`, `installedVersion` (live Helm version when readable), `latestVersion`, `latestSource`, `latestChannel`, `updateAvailable`, `imageUpdateAvailable`, `imageCurrent` and `imageLatest` from the current catalog snapshot and cached image drift. `locked` and `lockedDatasets` mark an app whose attached dataset is on a locked encrypted dataset (its route is withheld until the dataset is unlocked). When the lock state cannot be read, the app is still reported `locked: true` (the route is withdrawn, fail closed) with `lockedReason: "lockStateUnknown"` and an empty `lockedDatasets` (FR-ENC-09) |
| POST | `/api/apps` | Enqueue an install job: `{name, values, exposure?, baseDomain?, confirmed:true, privilegedConfirmed?:true, pool?: "<zfs pool>", env?: [{name, value, secret?}], source?, channel?, chartVersion?}`. `source`/`channel`/`chartVersion` pin the catalog entry the operator confirmed; a pinned version must match the chart resolved at job time, and the resolved source/channel/version are recorded for later upgrades (an app never silently switches to a different source that wins its name) | `env` requires the chart's `env` capability (otherwise 400) and is stored in the `naslos-env-<release>` Secret; see [app-catalog.md](app-catalog.md#environment-variables). `exposure.level` is the D9 exposure level `local|private|public` (legacy `localOnly` still accepted: true→local, false→public; auth+TLS both off stays local; Private requires TLS); `exposure.protectedPaths` lists path prefixes that stay behind Authelia while the rest of the host is public (used with `auth:false`). `exposure.internet` defaults to `true`; `false` installs the app with DNS + same-namespace egress only and is rejected for privileged or shared namespaces. `exposure.peers` optionally lists other installed app release names this app may call across per-app isolation namespaces (cross-app traffic is denied by default and opened via `<app>-peers` / `<app>-peer-ingress` policies). With `internet` on and a dedicated baseline namespace, the `<app>-internet` egress policy is applied before the Helm wait (and removed on failure, with a startup/reuse sweep for leftovers) so an app whose first start calls the public network (e.g. Bazarr) can become ready. `pool` puts every chart persistence PVC under `/var/mnt/<pool>/apps` through a pool-scoped StorageClass; the pool must exist. An Install for a name the platform already records is rejected with an `already installed; reconfigure or uninstall it` job error. `confirmed` is always required; an app whose catalog entry declares `privileged: true` additionally requires `privilegedConfirmed:true` (SEC-2026-D8). Values are merged with the catalog defaults and validated against its JSON schema inside the job, so a violation fails the job (the request is still `202`) (SEC-2026-D7). `datasets` is a list of registered dataset names (any number; duplicates are collapsed); with per-app isolation enabled each new app gets a reserved namespace, a PV/PVC per dataset for baseline apps, and every dataset is injected into the chart's `datasets` Helm value as `/datasets/<name>` (SEC-2026-D3) → `202 {jobId, state}`. The runner re-checks `privilegedConfirmed` against the catalog it resolves at job time. |
| GET | `/api/apps/{name}` | Record + release status, catalog fields (`displayName`, `icon`, versions), `isolated`, `dns` (the maintained DNS state: Public CNAME or Private A), and `env: [{name, value, secret}]` read from the env Secret (`value:null` for secret variables). The list endpoint does not read the Secret. Catalog secret values are masked at every nesting depth by JSON pointer (`redactedKeys`, e.g. `/postgresql/auth/password`); when no catalog entry and no persisted pointer list exist the values are omitted (`valuesOmitted:true`) instead of returned |
| PUT | `/api/apps/{name}` | Enqueue an upgrade job: `{values, datasets?, env?, source?, channel?, chartVersion?}` → `202 {jobId, state}`. Omitted pin fields keep the installed source/channel and resolve that exact catalog entry; a different `source` is an explicit migration. A nested secret echoed back as `null` keeps its stored value | An omitted `env` keeps the stored variables; `[]` removes them; a submitted list replaces them, where a `secret` variable with `value:null` keeps its stored value. The Secret is snapshotted and restored if Helm fails. An omitted `datasets` keeps the stored selection, `[]` detaches every dataset (an isolated app must keep at least one; the job fails otherwise) and a non-empty list reconciles adds/removes. A dataset change on a record outside a per-app isolation namespace fails the upgrade job with a reinstall message (the request itself is still `202`). New claims are created before Helm; removed claims are deleted and detached only after the upgrade succeeds. `{}` keeps stored values and datasets and is the update path used by the Installed UI. CPU/memory quantities under `resources` (flat or per component) are validated before Helm; an invalid quantity fails the job instead of timing out the wait. Aggregate totals are also checked against the app namespace's `naslos-app-quota` and fail with the quota name/limits. The drawer writes `{values:{resources}}` from its Resources editor; that object **replaces** the stored `resources` object (including its `requests`/`limits` and per-component maps), so an omitted key is cleared rather than deep-merged, and `{}` clears every limit. Explicit `null` entries are pruned as removals too |
| DELETE | `/api/apps/{name}` | Enqueue an uninstall job (removes the release, its route, the `naslos-env-<release>` Secret and the record) → `202 {jobId, state}` |
| GET | `/api/apps/jobs` | Lifecycle jobs: running plus the last ~20 finished |
| GET | `/api/apps/jobs/{id}` | One job's `state`, `stage`, `message` and `error` (the poll target) |
| GET | `/api/apps/updates` | Update summary `{count, apps:[{name, installedVersion, latestVersion, imageUpdate}]}` from records + catalog + the cached image-drift snapshot (no Helm or registry calls); drives the Installed tab badge and the Apps sidebar dot |
| GET | `/api/apps/namespaces` | Per-app namespace slot accounting: `{baseline:{provisioned, limit, used, available}, privileged:{...}}`. `provisioned` is the chart pool; `limit` is the usable count, raised/lowered from the Installed tab |
| PUT | `/api/apps/namespaces` | `{limit}` → `200` with the same shape. The limit may not exceed the provisioned pool (a larger pool needs a platform upgrade) or drop below the installed app count; it is persisted in `APPS_POOL_CONFIG` (`/var/lib/naslos/app-pool.json`) |
| GET | `/api/apps/usage` | Bulk CPU/RAM/network for every installed app, always `200`: `{available, sampledAt, error, apps:[{name, namespace, pods, cpuMillicores, memoryBytes, networkRxBytesPerSec, networkTxBytesPerSec}]}`. Numeric fields are `null` when unknown (no pods, or no network baseline yet). `available:false` + `error` when the kube client, RBAC or kubelet read fails, so the UI hides the metrics column instead of erroring. Network rates come from the summary's cumulative counters, so they are `null` until two samples exist. Server-cached ~4s with single-flight collection |
| GET | `/api/apps/{name}/exposure` | Exposure settings (including `level` and `protectedPaths`), the supported `levels` capability list (also on the `exposure` object), the app's own `baseDomain` (fallback primary), `primaryDomain`, `selectableDomains`, `ssoDomains`, `authAllowed`, `lastError` and `dns` (Private records show the A record to the NetBird IP; Local has none; Public the CNAME) |
| PUT | `/api/apps/{name}/exposure` | Partial update `{exposure, baseDomain?}`, re-render the route and the per-app Internet `NetworkPolicy`; omitted exposure fields keep their stored value (SEC-2026-D11), and an unconfigured `baseDomain` is rejected (400). The write is serialized with the app lifecycle lock, returns `409` while an install/upgrade/uninstall job for the app is running, and writes only the exposure-owned fields. `exposure.level` accepts `local|private|public` (legacy `localOnly` still maps; moving levels reconciles DNS, route and allowlist; `private` requires TLS and both auth/TLS off stays `local`); `exposure.protectedPaths` replaces the guarded prefix list; with `auth:false` the API emits a higher-priority `PathPrefix` route with Authelia and leaves the catch-all public. `exposure.internet` defaults to `true`; `false` removes the app's public-egress policy and is rejected with a 400 for privileged or shared namespaces |
| GET | `/api/apps/{name}/services` | Services the release rendered (route-target discovery/picker) |
| GET | `/api/apps/{name}/pods` | Pods and containers the drawer's log stream can attach to: `{namespace, pods:[{name, phase, startedAt, containers:[{name, ready, restartCount}]}]}`. Running pods first; a legacy app in the shared namespace is filtered by `app.kubernetes.io/instance` |
| POST | `/api/apps/{name}/dns/reconcile` | Converge the app's DNS record now and return the updated record: Public CNAME or Private A, with Private going through the same host-conflict/route-validation/lock gate as automatic reconciliation (a conflicting or validation-failing Private app stays `dns: null` and records `lastError`). DNS provider/record errors are stored in `dns.status`/`dns.error`; host-conflict and route-validation gate failures are recorded in `lastError` (the request is still `200`). A locked/unknown-dataset gate withdraws the route without changing `lastError`, and still cleans/retries Private DNS according to the remote-access observation (see [netbird.md](netbird.md)); a missing app is `404`. See [dynamic-dns.md](dynamic-dns.md#app-records-fr-dns-09) |
| GET | `/api/apps/{name}/quota` | Per-app namespace quota: `{available, namespace, hard:{requests.cpu, requests.memory, limits.cpu, limits.memory}}`; `{available:false}` for a legacy app without a dedicated quota. The drawer shows it and the upgrade path enforces it |

Install/upgrade/uninstall are **asynchronous** (FR-APP-18): the handler
validates and enqueues, then answers `202 {jobId, state:"running"}`; the UI
polls `GET /api/apps/jobs/{id}`. A job reports `kind` (`install`/`upgrade`/
`uninstall`), `app`, `state` (`running`/`succeeded`/`failed`), `stage`
(`preparing`/`installing`/`finalizing`) and `message`, and a failed job carries
`error`. A second job for an app that already has one running is `409`. Jobs
are in-memory (a restart abandons a running job; the app record and
`reconcileApps` are the durable outcome). `/api/apps/jobs`,
`/api/apps/updates` and `/api/apps/usage` are matched before
`/api/apps/{name}`, so `jobs`/`updates`/`usage` are never parsed as app names.

### Chart repositories (sources)

| Method | Path | Description |
| --- | --- | --- |
| GET | `/api/sources` | List configured sources |
| POST | `/api/sources` | Add a source `{name, url, auth, credentialsSecret?, channels?, commit?}`; `commit` is a full 40-char SHA and pins the clone. `official` is reserved for the seeded source (a collision is rejected), URLs must not embed credentials, and `lastError` masks any URL credentials a git error echoed |
| GET | `/api/sources/{name}` | Read one source |
| DELETE | `/api/sources/{name}` | Remove a source and its cached clones |
| POST | `/api/sources/refresh` | Refresh all sources, or one with `?name=` |

### Domains & certificates

| Method | Path | Description |
| --- | --- | --- |
| GET | `/api/domains` | List domains + cert-manager availability, plus `baseDomain`, `selectableDomains` and `ssoDomains`. Each domain carries `appRecordsDdnsEntry` and `appRecordsSupported` (provider is `ovh`/`cloudflare`) |
| POST | `/api/domains` | Add a domain `{baseDomain, dnsProvider, acmeEmail, environment, credentialsSecret?, providerConfig?, fields?, appRecordsDdnsEntry?}` (`fields` = provider fields; secret fields → a Secret). An explicit `credentialsSecret` must be a DNS-1123 name starting with `naslos-` (SEC-2026-D12). A create that names `credentialsSecret` and omits `fields` keeps the submitted `providerConfig` and does not require the provider's credential fields: the operator provisioned the Secret out of band (the documented MCP `domain_create` path). The Secret name, the submitted config and the effective solver are still validated. `appRecordsDdnsEntry` opts the domain into app CNAMEs; it must name a non-wildcard DDNS entry and the provider must be `ovh` or `cloudflare` (400 otherwise) |
| GET | `/api/domains/{domain}` | Read one domain |
| PUT | `/api/domains/{domain}` | Update the domain named by the path (re-renders its Issuer/Certificate). A body `baseDomain` must equal the path value; a mismatch is `400`, and an empty `baseDomain` is taken from the path. Omitted fields are preserved: `solver` (explicit `null`/`{}` clears a provider-rendered solver; passthrough still requires one), `credentialsSecret`, `fields`/`providerConfig`, and the record fields `environment`, `acmeEmail` and `appRecordsDdnsEntry` (the MCP `domain_update` body is partial; the UI always sends them, so an explicit value still applies and an explicit `null` app-record target still clears the link). The server-owned `primary`/`sso` flags are never changed by a PUT (`POST /api/domains/{domain}/sso` owns SSO). Field resolution runs on every update to a cert-manager provider, so a stored config is re-validated against the current provider schema and a `credentialsSecret` outside the DNS-1123/`naslos-` convention is `400`. A `dnsProvider` change needs the new provider's `fields` unless the target renders no provider-supplied credentials: switching to `passthrough` with a submitted `solver`, to a provider with no secret credential fields, or naming an out-of-band `credentialsSecret` with its `providerConfig` (validated and used for the new solver; the MCP `domain_update` path) is allowed (`400` otherwise). On a provider change the old `providerConfig` is never inherited; the submitted config is used for an out-of-band Secret, and required secret fields are enforced on the `fields` path. `lastError` is redacted against the stored solver/provider values before it is stored or returned |
| DELETE | `/api/domains/{domain}` | Remove a domain and its CRs |
| GET | `/api/domains/{domain}/certificate` | Certificate readiness/conditions |
| POST | `/api/domains/{domain}/sso` | Promote/demote a domain in the runtime SSO list: `{enabled}`. The primary is 400; demoting while an app requires auth on it, or a chart `SSO_DOMAINS` entry, is 409 |

> Start/stop is not implemented; `POST /api/apps/{name}/start|stop` has no route.

### DNS providers & Dynamic DNS

> Providers are declarative YAML, shared by domains and DDNS
> (see [dynamic-dns.md](dynamic-dns.md)). Credential values are never returned.

| Method | Path | Description |
| --- | --- | --- |
| GET | `/api/providers` | Provider definitions + `errors` from override files that failed to load. Each provider carries its `apiRights` (informational DNS-01 permissions) when defined |
| GET | `/api/ddns` | Entries + `enabled` + `intervalSeconds` |
| POST | `/api/ddns` | Create `{provider, zone, record, recordType, ttl, enabled, fields}` (secret fields → a `naslos-ddns-<id>` Secret in the key-custody namespace; an operator `credentialsSecret` must already exist there and start with `naslos-`) |
| GET | `/api/ddns/{id}` | Entry detail (Secret name + which fields are set, never values) |
| PUT | `/api/ddns/{id}` | Update; an omitted secret field keeps the stored value |
| DELETE | `/api/ddns/{id}` | Remove the entry and the credential Secret Naslos created (managed label or `naslos-ddns-<id>` name; an operator Secret is kept). **409** while a domain uses it as its `appRecordsDdnsEntry` |
| POST | `/api/ddns/{id}/run` | Force one reconcile even when the IP is unchanged |


### Disks, volumes & ZFS

| Method | Path | Description |
| --- | --- | --- |
| GET | `/api/disks` | Discovered disks from Talos (`talosctl get discoveredvolumes`) |
| GET | `/api/disks/health` | Per-disk SMART + ZFS health: Talos inventory merged with the agent's `smartctl` and `zpool status` data. `smartctlAvailable:false` is a normal 200 (virtio/USB/RAID); each disk may carry a `selfTest` block (last short/long result, running test) after the scheduler runs; see FR-DHK |
| POST | `/api/disks/selftest` | Run a SMART short/long self-test now: `{device, kind}`. Refused (`409`) when the disk already has a pending test or a scrub/resilver is running (per the node setting); the agent validates the device path (FR-DHK-07) |
| POST | `/api/disks/recommend` | `{disks:[...]}` → `VolumeAdvisor` topology recommendation |
| POST | `/api/setup/plan` | Read-only guided storage planner (`{poolName?, startFresh?}`; FR-SETUP): free disks grouped by kind (HDD vs SSD/NVMe, never mixed) and similar size, `most-space`/`balanced`/`most-protection` plans with per-pool usable bytes and tolerated failures, unassigned reasons, unsafe-layout warnings, importable pools with their datasets/shares/apps/VMs, and a keyed HMAC consent token per plan/importable pool (binds the exact plan, disk serials/sizes, bound existing-pool set and `issuedAt`; expires after 15 min) |
| POST | `/api/setup/apply` | Consent-bound background apply job (admin-only, audited) → `202 {jobId, job}`. Create requires the planner's `consentToken`; a changed plan/pool name/disk serial or size is `409`, a tampered token is `400`. `eraseConsent` must name each data-bearing disk by serial (`409` otherwise). A create runs only while no pool exists; `startFresh` (a start-fresh plan) + the exact `confirm:"start fresh"` (no whitespace or case normalisation) is required even on an empty node, and only the pools bound in the token may be destroyed. An `issuedAt` older than 15 minutes is rejected (`400`). `action:"import"` imports selected importable pools (allowed while pools exist) and never touches existing pools. Optional `checkDrives:true` runs SMART short tests first. Error bodies keep `error` for display and add a stable `code` where callers branch on it: `setup_job_running` (`409` while another setup job is running) and `consent_token_stale` (`400` for a malformed/invalid/expired consent token) |
| GET | `/api/setup/jobs` | `{jobs:[…]}` setup apply jobs (running plus recent finished) (FR-SETUP) |
| GET | `/api/setup/jobs/{id}` | Setup job detail with step progress (`pending`/`running`/`succeeded`/`failed`/`skipped`), message and error (`404` unknown) (FR-SETUP) |
| GET | `/api/volumes/zfs` | List ZFS pools via `naslos-agent` (`agent.ListPools`). Each pool carries `fragmentation_percent` when ZFS reports it (FR-RPT-05); the field is absent otherwise, never a synthesized zero |
| POST | `/api/volumes/zfs` | Create pool `{name, topology, disks, options, wipeConfirmed}` via `naslos-agent` (validated: ZFS-safe name, non-empty disks, known topology; a disk with an existing filesystem needs `wipeConfirmed`, a `zfs_member` disk is refused). `encryption`/`keyformat`/`keylocation` are refused before any disk is wiped; a follow-up property failure returns `201 {partial:true, warnings, repair}` with the pool left in place |
| GET | `/api/volumes/zfs/{name}` | Structured health data: the data device tree (`config`), IO stats, scan state, errors, parsed scrub/resilver `scanStatus`, RAIDZ `expand` progress, and the `special` vdev / `spares` / `logs` members (FR-STO-12/13/14/15/16) |
| DELETE | `/api/volumes/zfs/{name}?confirm=<name>` | Destroy a pool via `naslos-agent`. `confirm` must repeat the pool name; `force=true` adds `zpool destroy -f` (absent by default, so a pool with mounted datasets is refused rather than force-destroyed) |
| GET | `/api/volumes/zfs/{name}/health` | Structured health data (alias) |
| GET | `/api/volumes/zfs/import` | List pools available for import (on disk but not imported) |
| POST | `/api/volumes/zfs/import` | Import: `{"name":"tank"}` for one pool, `{"all":true}` for every importable pool. The agent imports with `-N`, remaps stored mountpoints to `/var/mnt/<pool>/…`, and mounts deliberately. `force:true` requires `confirm` equal to the name (or `all`) and is never implied. A missing/malformed body is a 400, never an implicit import-all |
| POST | `/api/volumes/zfs/{name}/devices` | Attach disks: `{disks, topology, force, wipeConfirmed}` → `zpool add`. Refuses a disk already in any pool (even with `force`), a disk holding a ZFS label, a non-`/dev` path, an unknown disk, and too few disks for the topology (FR-STO-08). A disk with another filesystem signature needs `wipeConfirmed`. |
| POST | `/api/volumes/zfs/{name}/raidz/expand` | Attach ONE whole disk to an existing top-level RAIDZ vdev (`zpool attach`; FR-STO-12): `{vdev?, disk, confirm, force?}`. `vdev` names a `raidzN-M` from the pool's status; when omitted the pool's only RAIDZ vdev is selected (refused when the pool has none or several). `confirm` MUST repeat the `disk` path because a RAIDZ expansion cannot be undone. `409` while a scrub, resilver or another expansion runs (FR-STO-12) |
| POST | `/api/volumes/zfs/{name}/spares` | Add a hot spare (`zpool add <pool> spare <disk>`; FR-STO-13): `{disk, force?}`. The response carries `autoActivated:false` because adding a spare does not itself activate one; the API health watcher consumes an `AVAIL` spare only on a pool that opted into `spare-autoreplace` (below). Use the replace route (FR-STO-16) to consume it by hand |
| DELETE | `/api/volumes/zfs/{name}/spares?disk=<path>` | Remove an idle hot spare (`zpool remove`; FR-STO-13). A path that is not a spare, and a spare currently `INUSE` for a failed disk, are refused |
| POST | `/api/volumes/zfs/{name}/cache` | Add an L2ARC read cache device (`zpool add <pool> cache <disk>`): `{disk, force?, wipeConfirmed?}` (admin, audited). Enforces disk-in-use, RAIDZ-expansion, and signature-wipe guards |
| DELETE | `/api/volumes/zfs/{name}/cache?disk=<path>` | Remove an L2ARC cache device (`zpool remove`; admin, audited). Refuses any disk not listed in the pool's `cache` group |
| GET | `/api/volumes/zfs/arc` | Read current ZFS ARC size, effective max (`c_max`), configured `zfs_arc_max`, and host RAM total (`READ_ONLY`) |
| PUT | `/api/volumes/zfs/arc` | Update `/sys/module/zfs/parameters/zfs_arc_max` at runtime (`{maxBytes}`; admin, audited). `0` resets to ZFS automatic default; non-zero values must be `>= 256 MiB` and leave `>= 1 GiB` host RAM headroom |
| GET | `/api/volumes/zfs/{name}/spare-autoreplace` | Read the per-pool hot-spare auto-activation opt-in (`naslos:spare-autoreplace`; FR-STO-13, admin): `{pool, property, enabled}`. A pool with no property (every pool predating this release) reports `enabled:false` |
| PUT | `/api/volumes/zfs/{name}/spare-autoreplace` | Set the opt-in (`{enabled:boolean}` → `zfs set naslos:spare-autoreplace=on|off`; FR-STO-13, admin, audited): `{pool, property, enabled}`. When on, the health watcher replaces a `FAULTED`/`UNAVAIL`/`REMOVED` leaf with an `AVAIL` spare after two consecutive faulted checks, never during a scrub/resilver and never twice for one vdev; each attempt alerts once and writes an audit entry |
| POST | `/api/volumes/zfs/{name}/special` | Add a mirrored special (metadata) vdev (`zpool add <pool> special mirror <d1> <d2>`; FR-STO-14): `{disks:[d1,d2], confirm?}`. Exactly two disks are required. `confirm` MUST equal the pool name when the data vdevs tolerate more than one failure (the mirror tolerates only one). On a RAIDZ pool the special vdev can never be removed and losing it loses the pool |
| POST | `/api/volumes/zfs/{name}/log` | Add one disk as a separate log (SLOG/ZIL) vdev (`zpool add <pool> log <disk>`; FR-STO-15): `{disk, force?}`. The disk must be an absolute `/dev` path, must belong to no active or exported pool and must not be mounted/held. A pool has at most one logs group (a second add is `400`), and the call is `409` while a RAIDZ expansion or scrub/resilver runs. Losing the SLOG costs write performance only: ZFS falls back to the main vdevs |
| DELETE | `/api/volumes/zfs/{name}/log?disk=<path>` | Remove a plain (unmirrored) log vdev (`zpool remove`; FR-STO-15). `disk` accepts the `/dev/...` path or the bare node the health response printed (`sdf`). A path that is not a top-level `logs` member and a whole `mirror-N` log group are refused (a mirrored log is replaced, not removed) |
| POST | `/api/volumes/zfs/{name}/replace` | Replace a failed member (`zpool replace [-f]`; FR-STO-16): `{old, new?, confirm, force?, wipeConfirmed?}`. `old` is a member name the health response printed (bare node or `/dev/...`); an empty `new` replaces in place, otherwise `new` is a free whole disk or an `AVAIL` hot spare of the same pool. The request requires `confirm=<pool name>`. A free disk passes the SAME FR-STO-08 guard as add-vdev (usable whole disk, in no active/exported pool, no ZFS label); a disk with another filesystem signature needs `wipeConfirmed:["<disk>"]` and `force:true`, exactly like `/devices`. A same-pool spare is resolved from the agent's own `zpool status` health (never the client) and skips that guard, because a spare is both a pool member and ZFS-labelled; its canonical `/dev/...` path is forwarded (a spare `zpool status` printed as a bare node such as `sdf` becomes `/dev/sdf`), and an `INUSE` spare is refused. Any other in-pool or labelled disk is still refused. The UI offers the pool's `AVAIL` spares as targets. `409` while a RAIDZ expansion runs |
| POST | `/api/volumes/zfs/{name}/offline` | Take a member offline (`zpool offline [-t]`; FR-STO-16): `{disk, temporary?}`. A hot spare, a stripe's only disk, the last usable leg of a mirror/raidz, and the only disk of a single-disk special/log/dedup group are refused |
| POST | `/api/volumes/zfs/{name}/online` | Bring a member online (`zpool online [-e]`; FR-STO-16): `{disk, expand?}`. A hot spare is refused |
| POST | `/api/volumes/zfs/{name}/attach` | Attach a whole disk to a mirror (`zpool attach [-f]`; FR-STO-16): `{vdev?, disk, confirm, force?, wipeConfirmed?}`. `vdev` is a top-level `mirror-N` or single-disk vdev from the pool's status (a single disk becomes a mirror); a RAIDZ vdev is refused (use `/raidz/expand`). `confirm` MUST equal the pool name. The attached disk passes the SAME FR-STO-08 guard as add-vdev (`wipeConfirmed` for a disk with another signature). `409` while a scrub/resilver/expansion runs |
| POST | `/api/volumes/zfs/{name}/detach` | Detach a disk from a mirror (`zpool detach`; FR-STO-16): `{disk, confirm}`. Only a member of a top-level mirror is accepted; detaching the last usable leg is a `400`; `confirm` MUST equal the pool name. `409` while a scrub/resilver/expansion runs |
| POST | `/api/volumes/zfs/{name}/scrub` | Start a scrub now (`202`). `409` while `zpool status` reports a scrub or resilver in progress (FR-STO-11) |
| GET/POST/DELETE | `/api/storage/schedules` | Periodic snapshot and scrub schedules (`{id, kind, target, cadence, runAt, keep, recursive, enabled}`; `?id=` deletes). Only one enabled snapshot schedule may cover a dataset tree (recursive overlap is refused; legacy duplicates are disabled on load), and an update that omits `enabled` keeps the stored value. Snapshot runs create `naslos-YYYY-MM-DD_HH-MM-SS` (UTC) and record `user:naslos:schedule=<schedule>` atomically in the same `zfs snapshot -o` call; an older agent is verified and falls back to the property write; if ownership still cannot be proven, the run removes only snapshots a successful read proves untagged (root + recursive descendants), never deletes on an unreadable read, and records a non-retryable failure. Retention prunes only snapshots carrying that property (plus legacy `naslos-auto-<schedule>-…` names for one release), never user snapshots; scrub runs are daily/weekly and report the scan result (FR-STO-10/11) |
| GET | `/api/datasets` | Every dataset with used/avail/refer/mountpoint plus exact `usedBytes` and `referencedBytes`, and `quotaBytes`/`refquotaBytes` when set (FR-ALT-11), plus `encryption` (`off` or the cipher), `keystatus` (`none`, `unavailable`/locked, `available`/unlocked) and `encryptionRoot` and `keyFormat` (`raw` or `passphrase`) (FR-ENC-04/05) |
| GET | `/api/datasets/registry` | List operator-registered datasets apps may mount (`{name, hostPath, shared, warningAcknowledged, createdAt}`) |
| POST | `/api/datasets/registry` | Register a dataset `{name, hostPath, shared, warningAcknowledged?}`. The path must be a mounted ZFS dataset below `/var/mnt`, must not overlap the Buddy store, and a `shared` dataset requires `warningAcknowledged:true` (400 otherwise). Attaching a registered dataset to an app is refused when its host path is on a locked encrypted dataset (FR-ENC-09) |
| DELETE | `/api/datasets/registry/{name}` | Unregister a dataset; existing app claims are untouched |
| POST | `/api/datasets` | Create: `{pool, name, options}` → `zfs create -p` (validated name + safe option subset, FR-STO-07). With `encryption` + `keyformat=raw` the API generates a 32-byte key into a Secret in the `naslos-keys` namespace, then sends it to the agent over the authenticated channel; the response is `201 {status, name, encryption, keystatus:"available"}`. With `keyformat=passphrase` the request carries a one-time `passphrase` that is never persisted or echoed; the agent feeds it to `zfs create` on stdin (`keylocation=prompt`), no Secret is created, and the response adds `keyformat:"passphrase", rebootRequiresPassphrase:true, passphraseRecoverable:false` (FR-ENC-05). A request-supplied `keylocation` is refused. A retry whose key Secret already exists is `409` rather than overwriting it (FR-ENC-03/06; see [dataset-encryption.md](dataset-encryption.md)) |
| PUT | `/api/datasets/{name}` | Edit dataset properties (FR-STO-17). `{name}` is the full `pool/name` with `/` URL-encoded as `%2F`. Body `{options}` accepts exactly `compression`, `recordsize`, `atime`, `quota`, `refquota`, `reservation`, `special_small_blocks` and `snapdir`; every value is validated server-side (create-path rules; quotas/reservation accept `none`), an unknown key is `400`, and an encrypted locked dataset is refused with an unlock hint. Admin-only and audited |
| GET | `/api/datasets/{name}/snapshots` | Per-dataset snapshots (FR-STO-18/19): `[{name, path, creation, usedBytes, referencedBytes, holds[], schedule, scheduleOwned, clones[]}]`, oldest first. `scheduleOwned` comes from `user:naslos:schedule` (FR-STO-10) |
| POST | `/api/datasets/{name}/snapshots` | Create a manual snapshot `{name}` (validated). Admin-only and audited (FR-STO-18) |
| DELETE | `/api/datasets/{name}/snapshots/{snapshot}?confirm=<dataset>@<snapshot>` | Destroy one snapshot. Typed confirm is the full `dataset@snapshot`; a snapshot with any hold or clone is refused with a clear reason before `zfs destroy`. No live-writer guard: deleting a recovery point cannot corrupt live data (FR-STO-18/20) |
| POST | `/api/datasets/{name}/snapshots/{snapshot}/hold` | Hold a snapshot `{tag}` (validated; no leading `-`, no whitespace/control). Admin-only and audited (FR-STO-18) |
| POST | `/api/datasets/{name}/snapshots/{snapshot}/release` | Release a snapshot hold `{tag}` (FR-STO-18) |
| POST | `/api/datasets/{name}/rollback` | Roll back with typed confirm: `{snapshot, confirm:<exact snapshot name>, destroyNewer?, acknowledgeWriters?}` (FR-STO-19). Without `destroyNewer` a rollback that would remove newer snapshots is `409` and lists them. With `destroyNewer` it is still refused (listing the paths) when a newer snapshot is schedule-owned, held or cloned. Live writers are refused: a running VM (`409`, use `/api/virt/vms/{vm}/snapshots/{snap}/restore`), a running replication/cloud job, and an enabled serving share or app-attached registry dataset (`attachedTo`) unless `acknowledgeWriters:true`; an unloaded registry fails closed. Snapshot destroy does not use this guard. Admin-only and audited |
| POST | `/api/datasets/{name}/clone` | Clone a snapshot to a new dataset in the same pool: `{snapshot, target}`. `target` is a validated new dataset path; the source name itself, another pool or an existing target is `400`/`409` (FR-STO-20) |
| POST | `/api/datasets/{name}/promote` | Promote a `clone` dataset (`origin` set) so it no longer depends on the origin snapshot (FR-STO-20). A non-clone and an encrypted clone are `409`; encrypted promote is refused until the key Secret migration ships. Admin-only and audited |
| DELETE | `/api/datasets?name=<pool>/<name>&recursive=true&confirm=<name>` | Destroy a dataset. `confirm` equal to the full name is required for EVERY destroy; non-empty needs `recursive=true`; a pool root dataset is refused. A zvol is refused (409; use `/api/zvols`), as is a VM dataset (`<pool>/vms/…`), an app-attached registered dataset, or a replication source/destination. The share guard matches ancestor and descendant paths in both directions and fails closed when shares are not loaded. The destroy is bound to the listed dataset GUID and only then are its key Secret(s) deleted (crypto-shredding); `keysDeleted` reports cleanup. A failed destroy restores mountpoint/canmount and keeps every key (FR-STO-09, FR-ENC-09) |
| GET | `/api/datasets/keystatus?name=<pool>/<name>` | Authoritative `zfs get` encryption state: `{name, encryption, keystatus, encryptionRoot, keyFormat, mounted}` (FR-ENC-04/05) |
| POST | `/api/datasets/unlock` | `{name}` → load a self-encrypted dataset's key from its Secret; for a passphrase-keyed dataset, `{name, passphrase}` re-enters the passphrase, which is forwarded once and never persisted. Admin-only, idempotent when already unlocked; a missing key Secret is `409` (restore it before unlocking). No key bytes or passphrase are returned (FR-ENC-03/04/05) |
| POST | `/api/datasets/lock` | `{name}` → unload the key and remove the transient keyfile. Refused while the dataset or a descendant is mounted; idempotent when already locked (FR-ENC-04) |
| POST | `/api/datasets/change-key` | `{name, keyformat:"raw"\|"passphrase", passphrase?}` → rotate an encryption root's key with `zfs change-key` (FR-ENC-10). `raw` mints a fresh key into the dataset's `naslos-keys` Secret (staged as `data.keyNext` before the rotation for crash safety, then promoted); `passphrase` sends the new passphrase once (fed to `zfs change-key` on stdin) and leaves no Secret (a stale one is deleted). Refused for a non-root dataset, a locked dataset, or missing/mismatched material. The response is `{status, name, keyformat}` and never echoes the key or passphrase. The config export is NOT a key backup: see `fullRestore:false` below |
| GET | `/api/datasets/quotas?dataset=<pool>/<name>` | Per-user and per-group quotas (FR-QUO): `{dataset, users:[{id, name, known, usedBytes, quotaBytes, used, quota}], groups:[…]}`. Names are resolved from LDAP; an id the directory no longer has is returned with `known:false` so a stale quota is still clearable. The dataset travels in the query (URL-encoded), like `/api/datasets/keystatus` |
| PUT | `/api/datasets/quotas` | Set a quota: `{dataset, kind:"user"\|"group", name, size}` (or `id` instead of `name`). `size` is a human binary size (`10G`, `512M`, bytes). The API resolves the name to its `uidNumber`/gid and sends only the numeric id to the agent. Refuses an unknown name, root/`<1000`, a non-directory id, and a zvol (`409`) (FR-QUO-01/03/04) |
| DELETE | `/api/datasets/quotas?dataset=<pool>/<name>&kind=user&name=alice` | Clear a quota (`zfs set userquota@<uid>=none`). Accepts `name` or a numeric `id`; a numeric id works for an identity the directory no longer has |
| GET | `/api/zvols?pool=<pool>` | List ZFS zvols (`volsize`, `volsizeBytes`, `volblocksize`, compression, used/avail/refer); omit `pool` for every pool |
| POST | `/api/zvols` | Create `{pool, name, size, options}` → `zfs create -V`. Validated name and size; only `volblocksize` (512–16M, power of two) and `compression` are accepted (FR-ZVOL-01/02) |
| PUT | `/api/zvols?name=<pool>/<zvol>` | Resize `{size}` → `zfs set volsize`; growth only, refused while the zvol is in use (FR-ZVOL-03) |
| DELETE | `/api/zvols?name=<pool>/<zvol>&confirm=<pool>/<zvol>` | Destroy a zvol. `confirm` must repeat the full name; a path that is not a `type=volume` and an in-use zvol are refused with 409 (FR-ZVOL-03) |

The pool page (`Pools → <pool> → Block volumes (zvols)`) is the UI for these
routes: it lists the pool's zvols, creates one with the `volblocksize`/
`compression` surface, grows one, and destroys one only after the full name is
typed as confirmation (FR-ZVOL-04); iSCSI export is still `[OPEN]`.

The actual ZFS work is delegated to `naslos-agent` on each node:
`chroot /host zpool …` / `chroot /host zfs …`. The API reaches the agent
through the headless `naslos-agent` Service in `naslos-privileged` (`:9090`, one
endpoint per node; see `charts/naslos/templates/agent-daemonset.yaml`),
overridable via the `AGENT_BASE_URL` env var.

Error contract for the ZFS endpoints:

| Situation | Status | Example |
| --- | --- | --- |
| Bad request (name/topology/disks validation) | `400` | `{"error":"invalid pool name ..."}` |
| Node has no ZFS (agent degraded mode) | `503` (forwarded from agent) | `{"error":"ZFS is not available on this node ..."}` |
| Agent unreachable | `502` | `{"error":"contacting agent at ...: ..."}` |
| Agent rejected the rendered share/user config | `502` | the change is reported as failed; a share create/update/delete is rolled back so the stored list matches what the node serves (AUD-2611-T10-1/T10-2) |

The actual ZFS work is delegated to `naslos-agent` on each node:
`chroot /host zpool …` / `chroot /host zfs …`.

### Guided storage setup (`FR-SETUP`, see [storage-zfs.md](storage-zfs.md#guided-storage-planner-fr-setup))

The planner is read-only and works only from the node's real inventory: Talos
disks and signatures, the agent's active pools read via the strict listing
(`GET /api/v1/pools?strict=true`, including each active pool's member disks and
topology), its importable pools (topology/disks parsed from the `zpool import`
config tree), and the API's datasets/shares/apps/VM records. A failed strict
read (reported as `502` with the underlying sanitized reason) or an active pool with an
empty/unknown member list or topology fails the request, never binding an
empty disk set. Every apply is a background job; the allow-list
of steps is fixed (`preflight`, optional `drive-check`, optional
`destroy-existing`, then one `create-pool:<name>` or `import-pool:<name>` step per
pool). The consent token is an HMAC-SHA256 over the exact plan payload (strategy,
pool names, topologies, disk devices, serials and sizes) with a per-process
random server key; it is never stored or logged. A restart invalidates
outstanding tokens and the operator re-runs the planner.

`POST /api/setup/plan` body and response (abridged):

```json
// request
{ "poolName": "tank", "startFresh": false }

// response
{
  "poolName": "tank",
  "startFresh": false,
  "generatedAt": "2026-12-18T10:00:00Z",
  "disks": [{ "device": "/dev/sdb", "serial": "SER-A", "size": 4000787030016,
              "kind": "HDD", "signatures": [], "hasData": false,
              "assigned": true, "group": "HDD-4000787030016" }],
  "groups": [{ "id": "HDD-4000787030016", "kind": "HDD",
               "minSizeBytes": 4000787030016, "maxSizeBytes": 4000787030016,
               "disks": [{ "device": "/dev/sdb", "serial": "SER-A", "size": 4000787030016 }] }],
  "plans": {
    "most-space": { "id": "most-space", "pools": [{ "name": "tank", "topology": "single",
                     "usableBytes": 4000787030016, "toleratedFailures": 0,
                     "warnings": [{ "code": "single_disk", "message": "..." }] }],
                   "usableBytes": 4000787030016, "warnings": [], "consentToken": "<token>" },
    "balanced": { "consentToken": "<token>", "...": "..." },
    "most-protection": { "consentToken": "<token>", "...": "..." }
  },
  "unassigned": [{ "device": "/dev/sda", "serial": "SYS", "size": 1000000000000,
                   "hasData": false, "reason": "system disk" }],
  "warnings": [{ "code": "erase_required", "message": "disk /dev/sde contains data (ext4); applying requires explicit erase consent for serial SER-E" }],
  "importablePools": [{ "name": "oldpool", "state": "ONLINE", "topology": "mirror",
                        "disks": ["/dev/sdf"],
                        "contents": { "datasets": ["oldpool/media"], "shares": ["media"],
                                      "apps": [], "vms": [] },
                        "consentToken": "<import-token>" }],
  "existingPools": [],
  "existingPoolsPresent": false,
  "canCreate": true
}
```

`POST /api/setup/apply` create body:

```json
{
  "action": "create",
  "plan": "balanced",
  "poolName": "tank",
  "consentToken": "<token from plan.balanced>",
  "eraseConsent": ["SER-DATA"],
  "startFresh": false,
  "confirm": "",
  "checkDrives": false
}
```

Import body (one token per selected importable pool):

```json
{
  "action": "import",
  "importPools": [{ "name": "oldpool", "consentToken": "<token from importablePools[0]>" }],
  "checkDrives": false
}
```

Statuses: `202 {jobId, job}` accepted (poll `GET /api/setup/jobs/{id}`);
`400` malformed body, unknown plan, missing/forged consent token, wrong
`confirm` phrase; `409` plan/pool/serial/size changed, a data disk missing from
`eraseConsent` by serial, an existing pool without start-fresh, or another setup
job already running; `500`/`502` when Talos/agent discovery fails (fail closed).

### Local replication (FR-REP)

Local replication copies one ZFS dataset to another dataset on the same node.
It is asynchronous: the request validates and enqueues, then the transfer runs
as a server-owned task with the agent's `zfs send` stream piped straight into
`zfs receive` (never buffered in the API). Jobs are in memory; the received
snapshots are the durable outcome. The `/replication` page uses these routes
for create, live progress, cancel and history (FR-REP-10).

| Method | Path | Description |
| --- | --- | --- |
| POST | `/api/replication/send` | `{source, destination, snapshot?, recursive?, pruneKeep?}` → `202 {jobId, status:"started"}` |
| GET | `/api/replication/jobs` | `{jobs:[…]}` running plus the last ~20 finished |
| GET | `/api/replication/jobs/{id}` | One job: state, progress, result, error (`404` unknown) |
| DELETE | `/api/replication/jobs/{id}` | Cancel a running job (`200 {"status":"cancelling"}`; `409` if already finished) |

Rules:

- `source` must be an existing dataset (`<pool>/<name>`); an exact match against
  the agent's dataset list is required. For an unencrypted source the destination
  must also exist and is never created implicitly; for an encrypted source the
  first raw send creates the destination, so it must not exist then (its parent
  must exist) and later runs target that existing replica. Identical paths, or
  either path nested inside the other, are refused with `400`.
- Without `snapshot`, the job creates
  `naslos-rep-<pair token>-<UTC timestamp>-<random>` on the source (recursive
  when `recursive` is true). A supplied snapshot must exist on the source.
- Incremental sends are chosen by the newest **snapshot GUID** shared with the
  destination (a differently named copy still counts); without one the job
  sends a full stream. `recursive` maps to `zfs send -r` (descendants, without propagating properties such as the source mountpoint).
- A full stream replaces the destination dataset's contents (treat the
  destination as a replica target); it is refused when the destination holds a
  snapshot that does not carry this pair's `naslos-rep-…` prefix or a child
  dataset. Incremental receives never use `-F`, so replication cannot delete a
  user snapshot.
- **Encrypted sources are sent raw** (`zfs send -w`; `-U` is never used) and the
  job reports `raw`. A raw full stream creates the destination, and
  `zfs receive -F` is refused for encrypted datasets, so a full send into an
  existing encrypted replica is refused (incrementals are fine). The replica
  keeps the source key: after the destination slot is claimed, the job writes
  the source key Secret under the destination and the agent loads it before
  finalizing the mount, so a reboot leaves the replica locked until the normal
  unlock. The replica Secret is created create-only: a leftover that parses for
  the destination and holds the source key is reused, any other existing Secret
  is `409` and never overwritten (it may belong to another dataset at that
  name). A destination whose encryption state or key differs from the source is
  refused (no mixed chains), a recursive raw send must have a single encryption
  root, and a recursive send over a plain tree containing an encrypted
  descendant (filesystem or zvol) is refused rather than decrypted (`400`,
  `409` for a key mismatch or a foreign Secret, `503` when the key client is
  unavailable).
- A recursive job still verifies every descendant when the root target already
  exists. Each missing child subtree is sent as its own full stream rather than
  rolling the destination back to an older base; a child carrying a same-named
  snapshot with a different GUID is refused.
- `pruneKeep` (0 = keep all, max 1000) keeps the newest N destination snapshots
  carrying the pair's prefix. Source snapshots created by replication are left
  in place.
- A second job writing the same destination (or a nested one) is `409` while it
  runs.

Job shape: `{id, source, destination, snapshot?, recursive, raw, pruneKeep?, state:
"running"|"succeeded"|"failed"|"cancelled", startedAt, finishedAt?, progress:
{bytes, estimatedBytes}, incremental, estimatedBytes?, result?: {status:
"replicated"|"up-to-date", baseSnapshot?, baseGUID?, toGUID?, bytes,
estimatedBytes, incremental, recursive, raw, prunedSnapshots, retentionError?,
durationSeconds}, error?}`.

The agent's streaming routes gained one optional argument each: `zfs send`
accepts `recursive=true` (`-r`), `/api/v1/zfs/receive/{dataset}` accepts
`raw=true` plus an `x-naslos-unlock-key` header (64 hex characters) that loads
the replicated key before the mount, and
`/api/v1/zfs/snapshots/{dataset}` accepts `recursive=false` to list only the
dataset's own snapshots (the default stays recursive for Buddy).

### Cloud backup (FR-REP-11/12/13, see [cloud-backup.md](cloud-backup.md))

Cloud backup streams `zfs send` into an S3-compatible bucket as separately
sealed chunks plus a signed manifest. The bucket never sees a dataset key or
plaintext; restore/verify need the NAS identity and KEK (and, for a raw chain of
an encrypted source, the dataset key). Destinations keep static credentials in
a Secret in the dataset-key namespace; every response and the config export
expose only `hasAccessKey`/`hasSecretKey`/`hasSessionToken`.

| Method | Path | Description |
| --- | --- | --- |
| GET, POST | `/api/cloud/destinations` | `{destinations:[…]}` / create (`201 {destination}`) |
| GET, PUT, DELETE | `/api/cloud/destinations/{id}` | Detail / update (blank credential fields keep the stored value) / delete (`409` while a job or schedule uses it) |
| POST | `/api/cloud/destinations/{id}/test` | `{ok, category?, conditionalCreate}` — bucket reachability, then the `If-None-Match` capability probe; `category` is one of `dns`, `blocked-address`, `tls`, `auth`, `bucket`, `region`, `network`, `unsupported` |
| POST | `/api/cloud/send` | `{dataset, destination, keepLineages?, forceFull?}` → `202 {jobId,status:"started"}` (`409` running, `412` no identity/credentials) |
| POST | `/api/cloud/restore` | `{destination, source, chain?, dataset, keyHex?, keepPartial?}` → `202`; `dataset` must NOT exist (`409`); a raw chain without a key is `412` |
| POST | `/api/cloud/verify` | `{destination, source, chain?, mode:"structure"\|"content"}` → `202`; reports every missing/bad index |
| GET | `/api/cloud/jobs` | `{jobs:[…]}` running first, then newest finished (max 20) |
| GET, DELETE | `/api/cloud/jobs/{id}` | Job detail / cooperative cancel (`200 {"status":"cancelling"}`; `409` when already finished) |
| GET | `/api/cloud/chains?destination=&source=` | `{chains:[…]}` newest first; `chain` is the link id, `lineage` the full's id |
| GET, POST, DELETE | `/api/cloud/schedules` | `{schedules:[…]}` / upsert / delete (`?id=`); each due destination gets its own job |

Rules:

- A destination is `{name, endpoint, region, bucket, prefix, pathStyle,
  allowInsecureHttp, enabled}` plus write-only `accessKeyId`,
  `secretAccessKey`, `sessionToken` (blank keeps; WP-1 has no clear-token flag)
  or an operator-managed `credentialsSecret` (must start with `naslos-cloud-`).
  The endpoint must be an origin (`https://host[:port]`, no path/query/userinfo);
  public endpoints are HTTPS on 443. RFC1918 endpoints require the
  `networkPolicy.cloudPrivateEndpoints` allowlist; `allowInsecureHttp` permits
  plaintext only for such a private endpoint and is audited. The pod/service
  CIDRs, the node IP, loopback, link-local/metadata, CGNAT and ULA are always
  refused, at connect time.
- A send creates `naslos-cloud-<token>-<UTC>` (one token per destination). An
  encrypted source is always sent raw (`-w`); a plaintext send of an encrypted
  source is impossible. Incrementals follow the newest published GUID still
  present locally; a new lineage starts with a full after `keepLineages`/size
  policy (`CLOUD_FULL_EVERY`, default 30, or when incrementals reach the full's
  size). Resume continues an interrupted link only when the snapshot pair and
  GUIDs still match.
- Object layout: `<prefix>/<source>/lineages/<lineage>/links/<sequence>-<chain>/chunks/<index>-g<generation>.nbc`
  and `…/manifest.json`. Chunk sealing/DEK wrapping/stream prefix are shared
  with Buddy; the manifest signature is domain-separated (`NCLOUD1|`) and is
  not bound to the destination id. Publishing the manifest is last.
- `keepLineages` (default 2, max 100) deletes whole old lineages only, newest
  link first, manifest before chunks. Local `naslos-cloud-` snapshots for that
  destination are pruned to the newest N.
- `forceFull: true` discards an interrupted resume link (its transient state and
  the snapshot that link created) and starts a new full lineage.
- Restore only creates a new dataset, preflights every chunk with a LIST,
  streams each link once, and asserts the target GUID after every receive. On
  failure the partial dataset is destroyed unless `keepPartial` is true; a raw
  restore writes a create-only replica key Secret. `keepPartial` keeps only the
  fully applied links: a failed first full leaves no dataset (ZFS discards it),
  so there is nothing to keep. The job error reports how many links were kept.
- An explicit `chain` restores/verifies that older restore point even when
  newer links exist; the anti-withholding anchor check applies only to the
  implicit newest restore point.
- Scheduled runs record `destinationResults` values `ok` or
  `failed: <category>`, emit `backup_success`/`backup_failure` with the `cloud`
  tag, and write an audit record. The scheduler runs in the API with a startup
  catch-up and a tick (`cloud.schedulerIntervalMs`).

Job result shape: `{chain, snapshot, kind, plainBytes, pruned?, chunks?,
missingIndices?, badIndices?}`; `chunks` is the real link chunk count (the
notification uses it). `GET /api/cloud/jobs/{id}` returns the job object
directly (`{id, kind, destination, source, dataset?, state, startedAt,
finishedAt?, error?, progress:{chunk, totalChunks?, plainBytes, uploaded,
skipped, link?, links?}, result?}`).

### Shares

| Method | Path | Description |
| --- | --- | --- |
| GET | `/api/shares` | List share definitions |
| POST | `/api/shares` | Create `{name, path, protocol(smb|nfs), …}` (AFP is rejected) |
| GET | `/api/shares/{name}` | Share detail |
| PUT | `/api/shares/{name}` | Update share fields |
| DELETE | `/api/shares/{name}` | Remove share |
| GET | `/api/shares/config/samba` | Generated `smb.conf` (text/plain) |
| GET | `/api/shares/config/nfs` | Generated NFS-Ganesha config (text/plain), not `/etc/exports` |

Share create/update accept the SMB-only booleans `shadowCopies`, `audit`, and
`recycleBin` (plus `encryptRequired` for SMB/AFP; all default false and setting
an unsupported option on an `nfs` share returns 400), exposed as **Previous
Versions**, **Audit file operations**, **Require SMB3 encryption**, and
**Enable Recycle Bin** toggles in the share form. The rendered
`/api/shares/config/samba` shows the resulting `vfs objects`, `shadow:*`,
`recycle:*`, `full_audit:*`, and `smb encrypt` directives. See [shares.md](shares.md#shadow-copies-previous-versions)
and [nfsv3.md](nfsv3.md) for NFSv3 (not served).

A share whose path is on (or beneath) a **locked encrypted dataset** is refused
on create/update (`400`, naming the dataset and the Unlock flow) and skipped on
reconcile: the Samba/Ganesha renderers omit it rather than serving an empty
mountpoint, and `GET /api/shares` reports `locked: true` for it. The `locked`
flag is transient and is not written to `shares.json`, so a restart never
starts with a stale locked share; the stored definition is unchanged, so
unlocking the dataset and re-applying brings the share back automatically. The
check fails closed: when the agent is unavailable or a dataset read fails, the
apply pushes a **reduced** config that omits every share whose path is on or
beneath a dataset known to be encrypted from the last successful read (encryption
is a create-time property, so that remembered set cannot be stale in the unsafe
direction) while shares on known-plain paths keep serving; with no successful
read ever (cold start) every share is omitted. It never re-publishes stale flags
that may now be wrong. If that reduced push itself fails, the API keeps a
pending-apply flag and the periodic key-state tick retries until the node
acknowledges the config. `POST /api/shares/apply` (and every mutation that
re-applies) therefore normally succeeds even while the agent's dataset read is
failing, but returns `502` when the config push to the agent fails (FR-ENC-09;
see
[dataset-encryption.md](dataset-encryption.md#locked-path-consumer-preflight-fr-enc-09)).

#### Share permissions (POSIX ACL editor)

Owner-gated like the other share routes (admin). The editor is restricted to
the allow-listed presets `private`, `group-read`, `group-write`, `public-read`
(FR-ACL-01); no arbitrary ACL text or entries are accepted.

| Method | Path | Description |
| --- | --- | --- |
| GET | `/api/shares/acl?path=…` | Live ACL of any path under `/var/mnt` |
| PUT | `/api/shares/acl` | Apply a preset to a raw path (`{path, preset, groups?, inherit?, recursive?, confirm_path?}`) |
| GET | `/api/shares/acl/presets` | The preset allow-list (`id`, `label`, `description`, `mode`) |
| GET | `/api/shares/acl/type?path=…` | The dataset's ACL type (`zfs get acltype`), `xattr`, descendant datasets, and the offered migration targets |
| POST | `/api/shares/acl/type` | Explicitly migrate a dataset's `acltype` (`{path, target, recursive?, confirm}`) |
| GET | `/api/shares/{name}/acl?path=…` | Live ACL of a share (optionally a subfolder within it) |
| PUT | `/api/shares/{name}/acl` | Apply a preset to a share or subfolder |
| POST | `/api/shares/{name}/acl/preview` | Effective access for one user (`{user, path?}`) |

The ACL response is `{share?, path, owner, group, mode, isDirectory, preset?,
access, default?, extraGroups, extraGroupNames, acltype, xattr, aclSupported,
aclSupportError}`. `preset` is omitted when the live owner/group/other classes
match no preset (a custom ACL). `access`/`default` entries are typed
`{tag:{kind:"UserObj"|"User"|"GroupObj"|"Group"|"Mask"|"Other", id?},
permissions:{read,write,execute}}`.

A PUT body is `{preset, groups?, extra_gids?, inherit?, recursive?,
confirm_path?, path?}`. `groups` are **LDAP group names** which the API resolves
to numeric gids (the host has no LDAP NSS); `extra_gids` carries numeric gids
the editor preserved from a live ACL that had no matching LDAP name, so a
`setfacl --set` write does not silently revoke them. `inherit` adds the
matching default (inheritable) entries; it is refused for a regular file.
`recursive` requires `confirm_path` to equal the resolved path (FR-ACL-04).
`dry_run: true` (camelCase `dryRun` also accepted) validates the whole request
and returns the mode/entries a write **would** produce, with `dryRun: true`,
without applying anything and without a write-audit entry (FR-ACL-09). A
recursive dry-run does not need `confirm_path`, since it changes nothing.

Every write reads the live ACL first, then enforces the service-account guard
(FR-ACL-02) against the path's **real** owner/group and the live effective
permission of the share serving identity (`10001:10000`): the preset must meet
`max(share requirement, live grant)`, so it may add access but never reduce it.
The API process identity (`65532:65532`) is not guarded as a serving identity:
it does not serve SMB or NFS, and it reads/writes ACLs only through the agent
(it does `stat` share paths directly for validation, with gid `10000` as a
supplemental group). A numeric header that does not parse is refused; a real
root owner/group (`0`) is accepted. The write then records a `shares.acl.set`
audit event.
A write is refused with a clear error unless the dataset is
`acltype=posix` with `xattr=sa` (OpenZFS stores and reports `posix`; the
`posixacl` spelling is accepted as an input alias, and `noacl` is an alias for
`off`). The response's `acltype` is the value `zfs` reported, so a supported
dataset reads `"acltype": "posix"` with `aclSupported: true` and an empty
`aclSupportError`; an `off`/`nfsv4` dataset or a non-`sa` `xattr` gives
`aclSupported: false` and a message naming the offending property. A recursive
apply runs `setfacl -R` with a
six-hour deadline (the route has no total HTTP deadline), so a large tree is
not cut off mid-write.

The preview returns `{uid, gids, aclPermission, shareAllows, allowed,
decidedBy, layers:[{layer:"share"|"acl", grants, reason}]}`. It is a
**calculation**, not a live probe: it evaluates the share's
`validUsers`/`validGroups` gate and the filesystem ACL, and does not model SMB
masks, `acl_xattr` or NFS `AUTH_SYS` identity differences (FR-ACL-05).

#### Dataset ACL type (FR-ACL-08)

`GET /api/shares/acl/type?path=…` returns
`{dataset, path, acltype, xattr, descendants, supportedTargets}` where
`acltype` is the value `zfs get acltype` reports (`posix` on OpenZFS) and
`descendants` lists the filesystem datasets a recursive change would touch.
`supportedTargets` is `["posix","off"]`: `nfsv4` is deliberately absent while
FR-ACL-07 is open.

`POST /api/shares/acl/type` with `{path, target, recursive?, confirm}` changes
the dataset's `acltype`. It is explicit: `target` must be `posix` or `off`, an
unchanged type is refused (`400`), and `confirm` must equal the **exact dataset
name** from the read (a missing/mismatched value is a `400`, and no host call
runs). A dataset that a share serves (enabled or disabled — the record still
owns the path), an app mounts, or a VM disk tree owns is refused with `409`
(a share/app mountpoint under a descendant is caught by the base subtree scan);
with `recursive: true` every descendant dataset is checked too, which additionally
catches a VM-named descendant (`<pool>/vms/…`) the base scan cannot see. Quiesce
or detach the consumer first. On success the agent snapshots the dataset
(`naslos-acltype-pre-<nanos>`; a recursive change uses `zfs snapshot -r`) and
runs an argv-only `zfs set acltype=<target> [-r] <dataset>`. The response
`{dataset, path, previousAcltype, acltype, recursive, descendants, snapshot,
rollback}` gives the operator rollback instructions. The rollback set is derived
from the snapshot listing (`zfs list -t snapshot -r`, filtered on the snapshot),
and a recursive migration aborts before applying if it cannot be enumerated
(removing the just-taken snapshot, since no type changed).

`acltype` is an **inheritable** ZFS property: a non-recursive change sets a
local value on one dataset, yet inheriting descendants follow it and are
reinterpreted too — but only the changed dataset was snapshotted. A recursive
change sets a local value on `descendants` as well and snapshots them.

The conversion limits are real: POSIX ACL entries are **not** translated when
`acltype` changes, so a dataset converted `off→posix` or `posix→off` keeps its
xattr state but its ACLs are reinterpreted. Rollback restores the previous type
with `zfs set acltype=<previous> [-r]`, then rolls back each snapshotted dataset.
In `zfs rollback`, `-r` deletes snapshots **newer than the target on the named
dataset** (a plain `zfs rollback` fails once any newer snapshot exists); it does
not recurse, so a recursive migration's rollback names every snapshotted dataset
individually (see [acl.md](acl.md)). Each rollback discards writes made after the
migration snapshot, and datasets created after it are not removed.

### Folders (Easy mode, see [easy-mode.md](easy-mode.md))

A **folder** is a composed object: a ZFS dataset, an enabled/browseable SMB
share rooted at that dataset's mountpoint (optionally flagged for Time Machine),
a permission preset from the existing ACL allow-list, and an optional daily
snapshot schedule ("Keep versions"). The routes are admin-only and audited
(`folders.create`, `folders.delete`) like the dataset and share routes they
compose; Easy mode is UI-only and does not widen RBAC.

| Method | Path | Description |
| --- | --- | --- |
| GET | `/api/folders` | Datasets with an **enabled, browseable SMB** share rooted exactly at their mountpoint → `folders` (matching shares tie-broken by plain name order); every other dataset → `advanced`. Disabled schedules are not Keep versions. Requires the share store to have loaded (`503` otherwise) and the agent (`502` on failure) |
| POST | `/api/folders` | Transactionally compose `{name, pool, preset, timeMachine?, keepVersions?, keep?}` (dataset → owner/mode `10001:10000` `02770` via agent → SMB share → ACL preset → optional schedule); `201` with `{status, name, dataset, path, preset, timeMachine, keepVersions, schedule, folder}` (folder is never null) |
| DELETE | `/api/folders/{name}?confirm=<folder name>` | Typed-confirmation delete of a folder: refuses NFS/disabled/non-browseable shares (`409`), preflights the dataset-destroy guards with its own share excluded, removes every exact-target snapshot schedule regardless of `enabled`, compare-and-deletes the share, then destroys the dataset recursively bound to its captured GUID |

Create request fields:

- `name` — the folder name; must satisfy both the share-name rules (≤80
  characters, no `/ \ [ ] " ' : * ? < > = + ; , # { }`) and the dataset
  component rules (starts alphanumeric; letters, digits, `.`, `_`, `-`). The
  dataset is `<pool>/<name>`, the share is `name` at
  `<SHARES_ZFS_BASE>/<pool>/<name>` (default `/var/mnt/<pool>/<name>`).
- `pool` — an existing ZFS pool; a missing pool is `404`.
- `preset` — one of the existing allow-listed ACL presets (`private`,
  `group-read`, `group-write`, `public-read`); unknown values are `400`.
  Applied with `inherit: true` through the existing share ACL handler and its
  service-account lockout guards (`shares.acl.set` audit included). Easy mode
  offers `private` as **Only me**, `group-read` as **Household can read** and
  `group-write` as **Household can read and write** (household = the standard
  users group).
- `timeMachine` — optional SMB Time Machine flag (default `false`).
- `keepVersions` — when `true`, creates an enabled daily snapshot schedule on
  the dataset at `02:00` UTC (default `keep: 7`); `keep` must be 1–365.

Preflight rejects (before creating anything) the VM-reserved folder name `vms`
(`<pool>/vms`; `409`), a dataset `<pool>/<name>` that already exists, a share
with that name, a path overlapping any existing share in either direction
(ancestor/descendant/equal via component-boundary `paths_overlap`), or an
unloaded `shares`/`samba_users` store (`503`). Both create and delete hold one
per-folder lock for their whole sequence; create also holds `lock_dataset(full)`
across dataset create → GUID capture → mountpoint verification → owner
provisioning (and through share creation). Success returns `folder` in the
same shape as a `GET /api/folders` entry, built from the created
dataset/share/schedule rather than a re-list:

```json
{
  "name": "Documents",
  "dataset": "tank/Documents",
  "pool": "tank",
  "path": "/var/mnt/tank/Documents",
  "used": "0",
  "avail": "1T",
  "share": { "name": "Documents", "path": "/var/mnt/tank/Documents", "protocol": "smb", "enabled": true },
  "timeMachine": false,
  "keepVersions": true,
  "schedule": { "id": "…", "kind": "snapshot", "target": "tank/Documents", "cadence": "daily", "runAt": "02:00", "keep": 7, "enabled": true }
}
```

**Transactionality.** Steps run in order dataset → dataset-root owner/mode
(`POST /api/v1/shares/dataset-owner`, `10001:10000` `02770` via the agent's
symlink-safe `set_share_owner` path) → share → ACL → schedule. The created
dataset's GUID and share identity are captured immediately. On any failure the
handler rolls back only what this request created in reverse order: delete the
schedule (if created; if its id cannot be determined, the schedule created for
that target is deleted and reported as rolled back or left behind), delete the
share with an APPLY_LOCK compare-and-delete helper that checks and deletes under
one store lock and leaves a replaced or modified share untouched (typed
Missing/Replaced/ApplyFailed* outcomes; Missing is not reported as left behind),
then destroy the dataset non-recursively only when its current GUID equals the
captured GUID (the ACL is removed with it). If the share rollback fails,
dataset rollback is aborted and both are reported. A pre-existing dataset,
share, ACL or schedule is never modified or destroyed. Config-import share
writes take the same APPLY_LOCK through a blocking helper, so they cannot
interleave with the compare-and-delete.
The response keeps the failing step's status and adds
`{failedStep, cause, rolledBack, leftBehind}`; when rollback itself fails,
`leftBehind` lists `{kind, name, error}` entries, the `error` text names them,
and the API writes a `folders.rollback.failed` audit record (component
`folders`) with the same details.

**Delete.** `confirm` must equal the folder (share) name (`400` otherwise,
before any mutation). The share must be an enabled, browseable SMB share that
points at a dataset mountpoint (`409` otherwise). The dataset-destroy guards
are preflighted with the folder's own share excluded (VM-owned datasets,
app-attached registry records, other overlapping shares, running
replication/cloud jobs, zvol/pool-root refusals); a preflight refusal is a
plain `{"error": ...}` with no `failedStep`/`rolledBack` and no mutations. The
folder's exact-target snapshot schedules are removed regardless of `enabled`
(only successful removals are tracked; not-found is already removed; a failed
removal is reported and the store's remove is transactional), the share is
deleted with the compare-and-delete helper, and the dataset is destroyed
recursively bound to the captured GUID (its Keep-versions snapshots and child
datasets). If share deletion fails, the tracked schedules removed before it
are restored with `put_checked` (a refused restore is reported in
`leftBehind`); the share handler's own failed `restore(previous)` is surfaced
in the error. If dataset destruction fails, the datasets are re-listed and the
share and tracked schedules are restored ONLY when the dataset still has the
captured GUID and mountpoint; otherwise they are NOT restored and the response
lists them in `notRestored` (also in the `folders.rollback.failed` audit). If
the re-list itself fails, nothing is restored and every `notRestored` entry,
the error and the audit carry `could not verify the dataset generation:
<error>`. An incomplete restore is reported in `leftBehind` and audited
`folders.rollback.failed`.
Concurrent deletes are serialised by the per-folder lock and never resurrect a
schedule.

### Buddy Backup (see also [buddy-backup.md](buddy-backup.md))

| Method | Path | Description |
| --- | --- | --- |
| GET | `/api/system/settings` | Admin: API-owned node settings. `buddy.receiveEnabled`/`receiveDataset` are declarative; paths are server-resolved (D1). Carries a secret-free `ups` section (target, policy, `credentialsSet` flag and the live `status`) — never a username or password — `smartSelfTests` (scheduler switch, `shortRunAt`/`longRunAt`, standby/scrub guards, per-disk last results), the `dr` schedule, the `setup` section (`completed`, `completedAt`, `steps`, `defaultMode`; FR-EASY-01), the `server` section (`displayName`, `timezone`; FR-EASY-11, schema v7 — display/declaration only, Talos and schedules stay UTC), the secret-free `remoteAccess` section (`enabled`, `managementUrl`, `lastApply`; FR-NB-01), and the `shareLinks` section (`enabled`, `publicReach`, `maxExpiryDays`, `publicDomain`, `publicUrl`, `publicDns`, `publicDnsError`; FR-LINK, schema v8 — both toggles default false after upgrade, public reach requires a managed domain with public app records and no app using the reserved `share` label). Model connections and per-dataset indexing also live on disk in `node-settings.json` (`ai`, schema v8/v9) but are served only by the admin `/api/ai/connections` and `/api/ai/datasets` routes, not this endpoint; `PUT` rejects unknown sections. `PUT` accepts partial `shareLinks` fields; turning `enabled` off withdraws `publicReach` too. Audited |
| PUT | `/api/system/settings` | Admin: enable/disable Buddy receive and choose the receive dataset, update the UPS section (`enabled`, `host`, `port`, `upsName`, shutdown policy, graceful VM timeout), `smartSelfTests`, the `dr` schedule and/or the `server` section (`displayName` ≤64 chars without control characters; `timezone` empty for UTC or an IANA-shaped name ≤64 chars; either field may be omitted to keep the stored value). Every supplied section is validated before any is applied, so a combined body that 400s changes nothing. Buddy: the agent validates the dataset (exists, mounted, unencrypted) and the API writes only under it; a registered app dataset or a share path is refused with `409` naming the owner. UPS credentials are supplied as `username`/`password` on this body only, written to the `naslos-ups-credentials` Secret (never echoed, never in the export); `username`+`password` must arrive together, an empty password clears them, and the body is validated before the Secret is written. Self-test: a bad `shortRunAt`/`longRunAt` is a `400`. Audited |
| POST | `/api/system/ups/test` | Admin: connect to a NUT server and read its variables. A JSON body (`host`, `port`, `upsName`, optional `username`/`password`) probes the **unsaved form** values, validated with the same rule as a save; an empty body probes the saved target. `400` on an invalid target or partial credentials, `502` on a connection/authentication failure; success returns `{connected,status,batteryPercent,runtimeSeconds,onBattery,lowBattery}`. A probe never changes a setting and never drives the shutdown policy. Audited |
| GET | `/api/system/ups/status` | Baseline-readable (dashboard card): secret-free UPS status (`enabled`, `configured`, `connected`, `status`, `batteryPercent`, `runtimeSeconds`, `onBattery`, `lowBattery`, `phase`, `shuttingDown`, `lastError`, `updatedAt`) |
| POST | `/api/system/ups/cancel` | Admin: abort a live shutdown and run the restore path (stops the sequence at any stage before power-off). `409` when no shutdown is in progress; `{status:"shutdown cancelled"}` on success. Audited |
| GET | `/api/remote-access/netbird` | Admin, audited (security read, **read-only**: never writes DNS/routes/certSAN): NetBird status `{enabled, managementUrl, serviceState: "running"\|"stopped"\|"absent", netbirdIp, connected, lastApply, lastPoll, setupKeyPending, cleanupFailed, managedDomain, managementHostname, dashboardUrl, rescueDashboardUrl, managementDns, managementRouteError, managementCertSanError, managementAutheliaError}`. `ext-netbird` comes from `talosctl get svc -o json`; `netbirdIp` is the `wt0` address; `connected` is service running AND `wt0` present; `managedDomain` is the selected OVH/Cloudflare-managed DNS domain (`null` when none); `managementHostname` is `nas.<managedDomain>`; `dashboardUrl` is `https://nas.<domain>` with a managed domain, else the raw-IP `https://<netbirdIp>` while connected; `rescueDashboardUrl` is always the raw-IP URL while connected; `managementDns` is the persisted `nas.<domain>` A-record state (`{fqdn, target, provider, zone, recordId, owned, status, error, updatedAt, baseDomain, credentialsSecret, providerConfig, refreshPending}`, or `null`; `providerConfig` is safe-filtered and never contains legacy credential fields); `managementRouteError`/`managementCertSanError`/`managementAutheliaError` are the last route/certSAN/raw-IP Authelia sync reconcile failures (`null` on success). `cleanupFailed` is true while a terminal `Failed` cleanup record awaits DELETE to clear it (including a failed revert whose key was already purged). The poll/connect/disconnect/IP-change/domain hooks also reconcile every Private app's DNS A record and route (`FR-NB-14/16`). Never returns the setup key (FR-NB-06/09/11) |
| PUT | `/api/remote-access/netbird` | Admin, audited: enrol NetBird. Body `{setupKey, managementUrl?, allowPrivateManagementUrl?}`; `setupKey` is required, bounded to 256 chars and limited to `A-Za-z0-9-_.+/=~`; a URL must be an `https` origin (no credentials/query/fragment/path) and is SSRF-guarded against private, loopback, link-local, CGNAT and non-routable ranges unless `allowPrivateManagementUrl: true`. Default management URL is `https://api.netbird.io:443`; a custom URL sets `NB_MANAGEMENT_URL`, never `NB_ADMIN_URL`. The key is stored only in the `naslos-netbird-setup` Secret (`setupKey` field in `naslos-keys`), written to a private 0600 patch file, applied with the guarded `--mode=try` path and dropped by a document replacement + Secret purge once `wt0` appears. Returns the `GET` status; `400` bad key/URL, `409` a change is already pending (remote access or FR-NET, serialised by one shared node-config mutation lock) or a terminal failed cleanup awaits DELETE, `502` apply failure (reverted), `503` Talos/Kubernetes unavailable. Cleanup retries use persisted per-stage completion, bounded exponential backoff (2 s to 120 s, 8 attempts) and a terminal `failed` state that raises `remote_access_cleanup_failed` and stops blocking FR-NET; `lastApply` is the post-patch timestamp. Responses, errors and audit records never contain the key; the setup key and key-bearing patch string are volatile-wiped in memory (with a compiler fence and a drop guard), the private 0600 patch file is zero-filled before unlink on success and partial-write/error paths (wipe failures logged), and a pre-existing `NB_SETUP_KEY` is stripped semantically from the snapshot (escaped key names removed, unrelated `NB_SETUP_KEY_*` kept) (FR-NB-02/03/04/05) |
| DELETE | `/api/remote-access/netbird` | Admin, audited: remove the `ExtensionServiceConfig` document (stopping `ext-netbird`, guarded with restore of a key-free snapshot on failure), purge the `naslos-netbird-setup` Secret and persist the cleared `remoteAccess` settings (back to defaults, disabled) before clearing pending/observing; `409` while an FR-NET change is pending. A purge failure never restores a key-bearing document. If rollback fails, both errors are surfaced and the existing retryable record keeps its target, stage flags and attempt budget (a rollback failure counts against it); a snapshot recovery record is created only when none existed. DELETE force-clears only a terminal `Failed` record after surfacing the error, leaving `Finalizing`/`Reverting` retryable records for the watchdog; DELETE is the escape path once a Failed record exists. Removes the owned `nas.<domain>` A record (adopted records are never deleted; a failure is persisted in `managementDns.error` and retried), the `nas.<domain>`/raw-IP dashboard routes, the raw-IP Authelia host and managed certSAN; serialized with reconciliation. Does not delete the peer on the NetBird management server (no API token, D8). Returns the `GET` status (FR-NB-01/04/09/10) |
| GET | `/api/buddy/status` | Owner view: free space, peers, stored backups. When receive is configured but currently refused (for example a seeded path under a share), it stays `503` but names the cause in `receiveRefusedReason` |
| GET, POST, DELETE | `/api/buddy/peers` | List / authorize / revoke peer keys (authenticated session required) |
| GET, POST | `/api/buddy/identity` | This instance's public key / create it (`replace` to overwrite) |
| POST | `/api/buddy/send` | Back a dataset up: `202 {"jobId","status":"started"}` immediately; the send runs under a server-owned context |
| GET | `/api/buddy/jobs` | List send jobs (running + recent finished) |
| GET, DELETE | `/api/buddy/jobs/{id}` | Job detail incl. progress / cancel (resume state is kept) |
| GET, POST, DELETE | `/api/buddy/schedules` | Scheduled backups (`hourly\|daily\|weekly` + run-at UTC, `pruneKeep`, `fullEvery` (default 30, 0 disables, forces a full send on the Nth run), `sendsSinceFull` (read-only counter)); delete takes `?id=` |
| POST | `/api/buddy/restore` | Restore into a dataset, or `{"verify":true}` to hash without touching ZFS |

### Notifications & metrics

| Method | Path | Description |
| --- | --- | --- |
| GET | `/api/notifications` | ntfy settings |
| PUT | `/api/notifications` | Update ntfy settings |
| POST | `/api/notifications/test` | Send a test notification (target must resolve to a public address; the host is resolved once and pinned at send time) |
| GET/PUT/DELETE | `/api/notifications/webhook` | Generic webhook channel settings / update / reset (`400` for an invalid or non-public URL) |
| POST | `/api/notifications/webhook/test` | Send a test webhook (`400` disabled, `502` delivery failure; the response never carries the token) |
| GET/PUT/DELETE | `/api/notifications/smtp` | SMTP channel settings / update / reset (`400` for a bad TLS mode, mailbox, credential pair or non-routable target). The response exposes `hasPassword`, never the password |
| POST | `/api/notifications/smtp/test` | Send a test email (`400` disabled, `502` delivery failure; errors carry no host or credentials) |
| GET/PUT/DELETE | `/api/notifications/syslog` | Syslog channel settings / update / reset (`400` for a bad protocol, facility or non-routable target) |
| POST | `/api/notifications/syslog/test` | Send a test RFC 5424 message (`400` disabled, `502` delivery failure) |
| GET | `/api/notifications/policy` | Capacity/quota alert policy: `enabled`, `poolWarningPercent`, `poolCriticalPercent`, `poolEmergencyPercent`, `quotaPercent`, `rearmMarginPercent` (FR-ALT-10/11) |
| PUT | `/api/notifications/policy` | Update the alert policy. Thresholds MUST be strictly ascending and within 1–100, and `rearmMarginPercent` MUST be below both `poolWarningPercent` and `quotaPercent`; a bad value or an explicit `null` for a required number is `400` and is not persisted. A store/IO failure after validation is `500`. Omitted fields keep their stored value |
| GET | `/api/metrics` | Full `SystemMetrics` object |
| GET | `/api/dashboard` | Dashboard-formatted subset (home screen) |

The saved SMTP channel is also the source for Authelia's notifier
(FR-IDN-22): after a successful `PUT`/`DELETE` the API renders the notifier
fragment and restarts Authelia only if it changed. With SMTP disabled the
filesystem notifier remains the fallback. Nothing about this is a Helm value, so
it survives a web upgrade; the alert channel itself is unchanged.

`SystemMetrics.cpu` carries `usagePercent`, `cores`, `loadAvg1/5/15`, `model`,
`temperatureC` (nullable) and `perCore[]` (`core`, `usagePercent`, optional
`frequencyMhz`). `/api/dashboard` exposes the same CPU fields as
`cpu.{usage,cores,model,temperatureC,loadAvg1,loadAvg5,loadAvg15,perCore}`.
Temperature is `null` when the node exposes no CPU sensor; the rest of the
metrics are unaffected.

`SystemMetrics.memory` carries the `/proc/meminfo` totals plus `arcSize` and
`arcMax`, the current ZFS ARC size and its upper bound (bytes). Both are `0`
when the host does not expose `/proc/spl/kstat/zfs/arcstats`.
`/api/dashboard` exposes them as `memory.arcSize` and `memory.arcMax`; the
dashboard shows ARC separately from application memory because the kernel
counts reclaimable ARC cache as used. The history store also records
`memory.arc_bytes` when ARC stats are available.

`/api/dashboard` also returns `zfs.lockedDatasets` (`[{name, mountpoint,
encryptionRoot}]`), the encrypted datasets whose key is not loaded. The
dashboard renders an "N datasets locked — Unlock" banner from it, linking to the
owning pool's page (FR-ENC-09; see
[dataset-encryption.md](dataset-encryption.md#locked-path-consumer-preflight-fr-enc-09)).

### Historical reporting (`FR-RPT`, see [reporting.md](reporting.md))

Admin-only, read-only routes over the bounded local history store. There is no
write endpoint; the API recorder owns writes.

| Method | Path | Description |
| --- | --- | --- |
| GET | `/api/reports` | Ranges, caps, store availability and the series registry (`key`, `kind`, `unit`, `id`) |
| GET | `/api/reports/series?range=24h\|7d\|30d&metric=...` | Downsampled points for up to 8 series; `series` is accepted as an alias for `metric` |

`range` is required and must be exactly `24h`, `7d` or `30d`; anything else is
`400 {"error":"range must be one of 24h, 7d, 30d"}`. The resolution is implied
by the range (60 / 300 / 3600 seconds). `metric` accepts a comma-separated
list; unknown keys are returned in `ignored`, never queried as identifiers.
Omitting `metric` returns the default dashboard set (CPU usage, memory usage,
memory used, then the first available families).

```json
{
  "range": "24h",
  "resolution": 60,
  "sample_interval_seconds": 60,
  "from": "2026-11-21T00:00:00Z",
  "to": "2026-11-21T23:59:00Z",
  "available": true,
  "error": null,
  "series": [
    {
      "key": "cpu.usage_percent",
      "kind": "cpu",
      "unit": "percent",
      "points": [[1732233600, 1.7, 12.4, 4.1, 3.2, 60]]
    }
  ],
  "ignored": []
}
```

Each point is `[bucket, min, max, avg, last, count]`; `bucket` is the epoch
second at the start of the bucket. Units are `percent`, `bytes`,
`bytes_per_s`, `celsius` and `load`. The window is `(from, to]`, so a complete
24 h / 7 d / 30 d view returns exactly 1 440 / 2 016 / 720 buckets at its stored
interval; a defensive response-wide factor keeps `sample_interval_seconds`
accurate if a series ever exceeds the cap. A disabled or unopenable store
answers `200` with `available:false`, an `error` string and no series, so the UI
can render an empty state instead of an error page.

### Host network settings (`FR-NET`)

| Method | Path | Description |
| --- | --- | --- |
| GET | `/api/network` | Inventory: hostname + source, resolver mode (`inherit`/explicit) and host-DNS flags, the primary link, and every physical link with live addresses, routes, effective config, speed/duplex and ring/WOL features |
| POST | `/api/network/changes` | Start one guarded change: `{link, addressing:"dhcp"/"static", addresses[], gateway?, mtu?, confirmLowMtu?, nameservers:{mode,servers}, searchDomains:{mode,domains}}` -> `202 {id, phase}`. Omitted fields are unchanged |
| GET | `/api/network/changes/{id}` | `{id, phase, link, target, deadline, error}`; phases `applying -> verifying -> awaiting -> applied / reverted / failed` |
| POST | `/api/network/changes/{id}/revert` | Apply the saved previous full machine config now -> `202` |

Validation is server-side and errors use `{"error": "..."}`: `400` invalid
input, `409` while a change is pending (or a system upgrade operation is
running), `404` unknown change, `503` when the API has no Talos client, and
`502` when the machine config cannot be parsed. A patch the node
rejects does not fail the POST: the change ends in `failed` and the detail
route reports the node's error. A change applies a certSANs union patch, then
`talosctl patch machineconfig --mode=try`, verifies the target address inside
the 60-second guard window, confirms with a different certSANs update, and
keeps the record `awaiting` for five minutes. Reverting re-applies the saved
full config, not a reverse patch. When the target address changes, the browser
and the operator's DNS or `/etc/hosts` entry must move to it; see
[deployment.md](deployment.md#day-2-network-changes).

`GET /api/network` shape (abridged):

```json
{
  "hostname": { "value": "<hostname>", "source": "auto-stable" },
  "resolvers": { "inherit": true, "nameservers": [], "searchDomains": [],
                 "searchInherit": true,
                 "hostDns": { "enabled": true, "forwardKubeDnsToHost": false } },
  "primaryLink": "<ifname>",
  "links": [{ "name": "<ifname>", "kind": "ether", "up": true, "mac": "<mac>",
              "mtu": 1500, "speedMbps": 2500, "duplex": "full",
              "addresses": [{ "address": "<cidr>", "source": "static" }],
              "gateway": "<ip>",
              "config": { "addressing": "static", "addresses": ["<cidr>"],
                          "routes": [{ "destination": null, "gateway": "<ip>" }],
                          "mtu": 1500 },
              "features": { "wol": [], "ringRx": 256, "ringTx": 256 } }],
  "appliance": { "domain": "<domain>", "lanCidr": "<cidr>" },
  "pending": null
}
```

### System upgrades (`FR-UPD`, see [installer-contract.md §7](installer-contract.md#7-web-upgrades-fr-upd))

| Route | Method | Body / result |
| --- | --- | --- |
| `/api/system/version` | GET | `{naslosVersion, chartVersion, talosVersion, kubernetesVersion, releaseTalosVersion, releaseKubernetesVersion, schematicId, profile, upgradable, updatesEnabled}` |
| `/api/setup/state` | GET | First-run setup state `{completed, completedAt: string\|null, steps, defaultMode}` (FR-EASY-01/02; `completedAt` is always present and `null` when unset); readable by every authenticated user (baseline). Returns `500` if node settings failed to load; while the agent-authoritative seed is pending it answers the fail-safe completed/Advanced state |
| `/api/setup/steps/{step}` | PUT | Admin + audited: `{status:"done"\|"skipped"}`. The step name is trimmed and ASCII-lowercased before validation (so `Storage` is stored as `storage`) and MUST then be a slug `[a-z0-9_-]{1,64}`; anything else is `400`. |
| `/api/setup/complete` | POST | Admin + audited: mark setup complete (`completedAt` set idempotently); Skip setup uses this |
| `/api/setup/rerun` | POST | Admin + audited: re-open the wizard (`completed:false`, `completedAt:null`, `steps:{}`; `defaultMode` kept) |
| `/api/system/updates` | GET | Cached check: `{enabled, upgradable, current, checkedAt, source, available, stepping:{allowed,reason}, blocked, error}` |
| `/api/system/updates/check` | POST | Run a check now; same shape as `GET /updates` |
| `/api/system/reboot` | POST | `?confirm=reboot` → `202 {status:"rebooting"}`. Plain Talos reboot (works on installer and `make install-vm` nodes). `400` without the confirmation token; `409` while a system operation, app job, Buddy send job, cloud job, local replication job or synchronous Buddy restore is active; `503` when the API has no Talos client. The response can be lost when the node goes down; poll `GET /system/version`. |
| `/api/system/operations` | POST | `{op:"naslos"\|"talos"\|"kubernetes", version?}` → `202 {operationId, job}`. `409` while an operation/app job/Buddy job/cloud job/replication job/Buddy restore runs; `412` for the profile, order, stepping or pool-health precondition |
| `/api/system/operations/current` | GET | `{id, op, from, to, phase, steps[], message, startedAt, finishedAt, result, attempts, log}`; `phase:"idle"` when no operation exists |

`available` is the verified candidate (`version`, `notesUrl`, `talosVersion`,
`kubernetesVersion`, `apiImage`) or `null`. The API never returns the pack
sha256 in this response; the Job receives it as the administrator-approved
value. All routes are admin-only (owner router), except the read-only
`GET /api/setup/state` which is baseline (`naslos_users`; FR-EASY-02).

### System config export/import (`FR-CFG`, see [spec.md §3.15](spec.md#315-system-config-exportimport-fr-cfg))

Scheduled disaster-recovery config backups (FR-CFG-08) reuse this export. The
`dr` section of `PUT /api/system/settings` carries `enabled`, `cadence`,
`runAt`, `keep`, `cloudDestinations` and `buddyReceivers`; the run status and
the escrow-checklist acknowledgements are server-owned and not client-writable.
See [disaster-recovery.md](disaster-recovery.md) for the end-to-end story.

| Method | Path | Description |
| --- | --- | --- |
| GET | `/api/system/config/export` | Versioned, secret-free JSON download of the declarative records. Admin-only owner route; `Content-Disposition: attachment` and `Cache-Control: no-store`. Always carries `fullRestore:false` and `backupGaps` (encrypted dataset keys, provider credentials, secret app values, Buddy identity/KEK): it is a declarative-record snapshot, not a full restore (FR-CFG-05, FR-ENC-10) |
| POST | `/api/system/config/import` | Strict import of that envelope. Default is a dry-run report; `?apply=true&confirm=apply` writes the plan. Admin-only owner route; body limit 8 MiB |
| POST | `/api/system/dr/backup` | Run every configured disaster-recovery target now. Returns the per-target outcome map and the updated `dr` settings; `502` when a target failed (FR-CFG-08). Admin-only, audited |
| GET | `/api/system/dr/backups` | List remote config backups (target, chain, sequence, createdAt, size). No plaintext. Admin-only |
| POST | `/api/system/dr/restore` | Fetch + unseal one remote config backup and feed the config import flow. Body `{ "target", "chain", "apply", "confirm" }`; `apply:true` requires `confirm:"apply"`. Admin-only |
| PUT | `/api/system/dr/ack` | Mark an escrow-checklist item acknowledged. Body `{ "item", "acknowledged" }`. Admin-only |

```json
{
  "kind": "naslos-config-export",
  "schemaVersion": 1,
  "generatedAt": "2026-11-21T22:00:00Z",
  "naslosVersion": "0.7.0",
  "baseDomain": "example.test",
  "shares": [
    { "name": "media", "path": "/var/mnt/tank/media", "protocol": "smb",
      "description": "Media", "readOnly": false, "browseable": true,
      "allowedHosts": [], "validUsers": [], "validGroups": [],
      "timeMachine": false, "noRootSquash": false,
      "shadowCopies": true, "audit": true, "enabled": true }
  ],
  "storageSchedules": [
    { "id": "snap-1", "kind": "snapshot", "target": "tank/media",
      "cadence": "daily", "runAt": "02:30", "keep": 7,
      "recursive": true, "enabled": true }
  ],
  "buddySchedules": [
    { "id": "buddy-1", "dataset": "tank/media", "source": "tank/media",
      "receivers": ["peer-a"], "cadence": "weekly", "runAt": "Sun 03:00",
      "pruneKeep": 5, "enabled": true }
  ],
  "cloudDestinations": [
    { "id": "cloud-1", "name": "offsite",
      "endpoint": "https://s3.us-west-004.backblazeb2.com",
      "region": "us-west-004", "bucket": "naslos-backups", "prefix": "host1",
      "pathStyle": false, "allowInsecureHttp": false, "enabled": true }
  ],
  "cloudSchedules": [
    { "id": "cloud-sched-1", "dataset": "tank/media",
      "destinations": ["cloud-1"], "cadence": "weekly",
      "runAt": "Sun 03:00", "keepLineages": 2, "enabled": true }
  ],
  "domains": [
    { "baseDomain": "example.test", "dnsProvider": "cloudflare",
      "providerConfig": { "proxied": "false" }, "acmeEmail": "ops@example.test",
      "environment": "production", "primary": true, "sso": true,
      "appRecordsDdnsEntry": null }
  ],
  "ddnsEntries": [
    { "id": "ddns-1", "provider": "duckdns", "zone": "example.test",
      "record": "home", "recordType": "A", "ttl": 0, "enabled": true,
      "providerConfig": {} }
  ],
  "apps": [
    { "name": "demo", "source": "naslos", "channel": "stable",
      "chartVersion": "0.1.0", "baseDomain": "", "exposure": { "subdomain": "demo",
        "tls": true, "auth": true, "level": "public", "localOnly": false, "protectedPaths": [],
        "internet": true, "service": "", "port": 0, "scheme": "" },
      "datasets": ["media"], "privileged": false,
      "env": [{ "name": "API_TOKEN", "secret": true }],
      "values": { "replicas": 2 }, "redactedKeys": ["adminPassword"],
      "valuesOmitted": false }
  ],
  "datasetRegistry": [
    { "name": "media", "hostPath": "/var/mnt/tank/media", "shared": false,
      "warningAcknowledged": false }
  ],
  "nodeSettings": {
    "buddy": { "receiveEnabled": true, "receiveDataset": "tank/naslos-buddy" },
    "ups": { "enabled": false, "host": "", "port": 3493, "upsName": "",
             "shutdownTrigger": "batteryPercent", "batteryPercent": 20,
             "onBatterySeconds": 300, "gracefulVmTimeoutSeconds": 120 },
    "smartSelfTests": { "enabled": true, "shortRunAt": "Sun 02:00",
                        "longRunAt": "1 03:00", "skipStandby": true,
                        "skipDuringScrub": true },
    "dr": { "enabled": false, "cadence": "daily", "runAt": "03:30", "keep": 7,
            "cloudDestinations": [], "buddyReceivers": [] },
    "setup": { "completed": true, "completedAt": "2026-12-18T10:00:00Z",
               "steps": {}, "defaultMode": "advanced" },
    "server": { "displayName": "", "timezone": "" },
    "ai": { "connections": [], "datasets": [] }
  }
}
```

Every list section is an array (never `null`), including when the subsystem is
unavailable; `nodeSettings` is the one object section. Runtime state is not exported: `lastRun`/`lastResult`/`lastError`/
`nextRun`, per-receiver and per-destination results, cloud credential flags,
`conditionalCreate` and server-owned timestamps are omitted. Cloud destinations
are exported without credentials or the Secret name, and a created destination
is listed in the report's top-level `requiresCredentials`.

`nodeSettings.ai.connections` carries only secret-free connection metadata
(`id`, `name`, `provider`, `baseUrl`, models, dimension, `privateNetwork`,
`enabled`), and `nodeSettings.ai.datasets` carries the per-dataset indexing
settings and cloud consent (never keys); neither the API key nor the
server-owned `hasApiKey` flag is exported. The import accepts that shape for
round-tripping, refuses any credential-shaped/unknown field such as `apiKey`,
reports `ai` as API-owned/skipped, and never imports keys — re-enter them via
`/api/ai/connections`. `shareLinks` and `remoteAccess` are live node toggles
and are not exported; `backupGaps` lists the `naslos-ai-*` Secrets.

The export is **not** a Secret dump and the API never reads a Kubernetes Secret
or the Buddy identity/KEK file. It excludes passwords, API/ntfy tokens, DDNS and
domain credential values **and credential Secret names**, `credentialFields`,
rendered cert-manager `solver` objects, TLS private keys, Buddy identities/peer
keys/KEKs and all Secret data. App `values` have the catalog's secret-marked
keys removed at any depth (their names are listed in `redactedKeys`); if the
catalog cannot be read, `values` is omitted and `valuesOmitted` is `true`.
Free-form value/provider keys that look like credentials (`password`, `passwd`,
`passphrase`, `secret`, `token`, `credential`, `privateKey`, `tls.key`, `apiKey`,
`accessKey`, `consumerKey`, `applicationKey`, `kek`) are removed even when a
provider schema forgot to mark them. Domain and DDNS `providerConfig` is
projected to the keys the provider schema declares non-secret; unknown keys,
free-form value templates that can embed a credential (the generic DDNS
`updateUrl`/`body`) and configs for an unknown provider are omitted.

#### Import semantics

`POST /api/system/config/import` takes the export document above as its raw
body. It is strict: `kind` and `schemaVersion` must match, unknown top-level or
record fields are rejected, and credential-shaped keys are refused rather than
stripped. The default is a dry-run plan; an apply needs both query parameters:

```bash
curl -sk -X POST "https://<naslos-host>/api/system/config/import?apply=true&confirm=apply" \
  -H "Content-Type: application/json" --data-binary @naslos-config-export.json
```

Share records include the SMB options `shadowCopies`, `audit`, `encryptRequired`,
and `recycleBin`.
A newly created share takes the exported values; an existing share keeps its
local SMB options because the import never toggles them. Older documents that
omit any of these keys default them to `false`. A share record that
fails validation (for example SMB-only options combined with an NFS record) is
skipped with a per-record reason instead of rejecting the whole document.

The response is a per-section report. `id` is present for server-keyed records
that already exist, including dry-run updates; records that would be created
omit it until an apply mints the server ID:

```json
{
  "kind": "naslos-config-import",
  "schemaVersion": 1,
  "dryRun": false,
  "applied": true,
  "sections": {
    "shares": {
      "created": [{ "entry": "media" }],
      "updated": [],
      "unchanged": [],
      "skipped": [],
      "failed": [],
      "notes": ["share records were written; POST /api/shares/apply pushes them to Samba and NFS"]
    },
    "ddnsEntries": {
      "created": [{ "entry": "cloudflare example.test/home A", "id": "1f0c..." }],
      "updated": [],
      "unchanged": [],
      "skipped": [],
      "failed": [],
      "notes": ["provider credentials are not exported; enter them with PUT /api/ddns/{id} before the entries can update"]
    },
    "apps": {
      "created": [],
      "updated": [],
      "unchanged": [],
      "skipped": [{ "entry": "demo", "reason": "not installed; reinstall it from the catalog and re-enter secret values" }],
      "failed": [],
      "notes": ["apps are installed from the catalog, not by config import; secret values and environment values must be re-entered"]
    }
  },
  "totals": { "created": 2, "updated": 0, "unchanged": 0, "skipped": 1, "failed": 0 },
  "warnings": []
}
```

Exported IDs are never trusted. Existing records are matched by natural key
(share name, schedule kind + dataset/pool, buddy dataset + source, provider +
zone + record + type, base domain, dataset name); new records get
server-generated IDs. Records absent from the import are never deleted, a
credential Secret is never read or overwritten, and an ambiguous existing match
is skipped instead of guessed at. A domain that references an imported DDNS
entry is remapped to the server-generated DDNS ID, even when the domain itself
would otherwise be unchanged. A provider change clears the previous provider's
credential Secret and asks for re-entry. If the agent is reachable,
share paths and dataset/pool targets are revalidated read-only against the
node; without an agent the report carries a warning that only structural
validation ran.

Apps are validated but not installed: the app section is reported skipped with
the catalog follow-up. Provider credentials are never imported, so a created
domain or DDNS entry is reported with the existing endpoint to enter them.

This document is distinct from the installer **recovery ZIP**
([installer-contract.md §2](installer-contract.md#2-cluster-objects-the-installer-depends-on)):
the recovery ZIP is bootstrap material (`talosconfig`, machine config, Talos
secrets, `kubeconfig`, schematic/ISO facts) used to rebuild a lost control
plane, while this export/import is application-config JSON with no PKI,
kubeconfig or Secret material. Neither replaces the other; back up the recovery
ZIP offline and store this export beside your data backups.

### Logs & terminal (WebSocket)

| Method | Path | Description |
| --- | --- | --- |
| GET | `/api/namespaces` | Namespace names, for the terminal's picker |
| GET | `/api/pods?namespace=naslos-privileged` | Pods with their containers, phase, readiness, and a `terminal` flag marking the shell container (the terminal UI probes the candidate namespaces) |
| GET | `/api/ws/logs?namespace=&pod=&container=&tail=` | Stream a pod's live logs |
| GET | `/api/ws/exec?namespace=&pod=&container=&shell=` | Interactive exec (xterm). Defaults: namespace = the Naslos namespace, shell = `sh`, container = the pod's only container. Rejected (403) when `Origin` is foreign |

### Request trust

Owner and user routes require Traefik's `X-Naslos-Proxy-Secret` **and** a peer
address inside `TRAEFIK_CIDR`; a request without `ConnectInfo` is refused (fail
closed). Unsafe methods additionally require a same-origin browser context
(`Sec-Fetch-Site: same-origin` or a matching `Origin`) and, when a body is
present, `Content-Type: application/json`; otherwise the API returns 403/415.
Non-browser clients that send neither header are unaffected. The one exception
is `POST /api/virt/images/upload`, which streams `application/octet-stream`
chunks, plus the FR-FILE upload chunk route
`PUT /api/files/upload/{sessionId}/chunk` (exact method and path; no other
`/api/files/*` route). The same-origin checks still apply and octet-stream is
not a CORS-safelisted content type, so cross-origin requests still force a
preflight.

`/api/ws/logs` reads the pod log stream (tail 200 lines, follow); the Installed
drawer uses it with a pod from `/api/apps/{name}/pods`. The API pod needs the
`pods/log` subresource (`get`) in the app namespace, granted by the per-namespace
isolation ClusterRole.
`/api/ws/exec` uses the Kubernetes `remotecommand` SPDY executor over a websocket.

Both WebSocket endpoints refuse an upgrade whose `Origin` does not match the
request host (or a configured domain); a non-browser client that sends no
`Origin` is allowed. This restores the Go `CheckOrigin` (NAS-009).

**Frame protocol** (the two are split by frame type so a resize can never be
typed into the shell as garbage):

| Frame | Meaning |
| --- | --- |
| binary | raw keystrokes → stdin |
| text | JSON control message: `{"type":"resize","cols":N,"rows":N}` |

**Preflight.** A plain `GET /api/ws/exec` (no `Upgrade` header) validates the
target and answers with the resolved `namespace`/`pod`/`container`/`shell`, or
the reason it cannot attach (404 unknown pod, 400 unknown shell or ambiguous
container, 409 pod not running). The terminal calls this before opening the
socket, because a browser cannot read the HTTP status of a failed websocket
handshake. `shell` is limited to `bash`, `sh`, `ash`, `zsh` - the endpoint runs a
shell, never an arbitrary command.

### Virtual machines (`FR-VMT`, see [virtual-machines.md](virtual-machines.md))

| Method | Path | Description |
| --- | --- | --- |
| GET | `/api/virt/capabilities` | Node preflight: KVM, CPU model, nested, physical NICs, whether the supervisor image ships the OVMF Secure Boot firmware pair (`secureBoot`) and `swtpm` for a per-VM TPM 2.0 (`tpm`), the usable LAN bridges (`bridges: [{name, members, mtu, up}]`, allow-list ∩ sysfs bridge link ∩ `/etc/qemu/bridge.conf`) and `lanReady` (a usable bridge, executable `qemu-bridge-helper`, usable `/dev/net/tun`; false on a default install with no `virt.lanBridges`). Fields are additive; 503 when the supervisor is not deployed/reachable |
| GET | `/api/virt/vms` | VM records merged with live state (`running`/`stopped`/`unknown`; live `pid`, `cpuPercent`, `memUsedMiB`, `unexpectedExit`, `lastError`) |
| POST | `/api/virt/vms` | Create: validates (`secureBoot` and `tpm` are UEFI-only and default off; `net.mode: "lan"` requires `net.nic` naming the bridge and no port forwards — `422` — and `nat` forbids `net.nic`, `422`), then for `lan` consults the supervisor capabilities (503 fail-closed when unreachable; `409` naming the configured bridges when the bridge is unusable or `lanReady` is false), creates `<pool>/vms/<name>` (quota = disk size) + the pool's `vms/isos` library via the agent, stores the record, pushes the desired config; rolls the record back if the push fails |
| GET/PUT/DELETE | `/api/virt/vms/{name}` | Detail (merged view) / update (name, pool, `disk.format`, `disk.bus` and `disk.sourceImage` immutable; a `disk.sizeGB` change is 409 until a resize API exists; network-mode validation is the same as create — `422` for `lan` missing `nic`/carrying forwards or `nat` carrying `nic`, 503/409 from the LAN capability gate; switching to `nat` clears the stored `net.nic`; the supervisor recreates the QEMU process when the rendered args change, including a NAT↔LAN switch on a running VM) / delete (`?confirm=<name>` required; 409 unless vmd reports the VM `stopped`, 503/502 when vmd is absent/unreadable; destroys the dataset, restoring the record if the destroy fails) |
| POST | `/api/virt/vms/{name}/start` `stop` `force-stop` `restart` | Lifecycle. `stop` = graceful ACPI shutdown (vmd escalates to SIGTERM/SIGKILL); `restart` = force-stop + start |
| POST | `/api/virt/vms/{name}/disk/import` | Convert a library image (`{source:"isos/<file>", confirm?}`) into the VM's disk with `qemu-img`. vmd probes the source (format allow-list `qcow2`/`raw`/`vmdk`/`vdi`/`vhdx`, refuses a backing file and a virtual size over `disk.sizeGB`), converts to a staging file in the VM dataset and renames atomically. 409 while the VM runs or without `confirm=<name>` to replace an existing disk; 413 when the virtual size is too large; 507 when the converted copy does not fit the dataset quota |
| GET | `/api/virt/vms/{name}/disk/export?format=qcow2\|raw` | Stream a stopped VM's disk (`application/octet-stream`, `Content-Disposition: attachment`). 409 unless vmd positively reports the VM `stopped` (fail closed: 503/502 when vmd is absent/unreadable); 507 when the copy does not fit the dataset quota; the supervisor's staging copy is deleted when the transfer ends |
| GET/POST | `/api/virt/vms/{name}/snapshots` | List / create a ZFS snapshot of the VM dataset (validated name) |
| POST | `/api/virt/vms/{name}/snapshots/{snap}/restore` | `zfs rollback -r` (`?confirm=<name>` required); 409 unless vmd reports the VM `stopped`, 503/502 when vmd is absent/unreadable; newer snapshots and all later guest state are destroyed, stated in the response |
| GET | `/api/virt/images?pool=` | Per-pool library listing plus in-flight imports and their last errors |
| POST | `/api/virt/images/upload?pool=&name=&offset=&final=&owner=&confirm=` | One upload chunk, `application/octet-stream` (one of the API's two non-JSON bodies, scoped to this route alongside the FR-FILE upload chunk route), streamed through to the supervisor. `owner` is **required** on every chunk: 1-128 printable ASCII characters that identify the upload session; a chunk with a different owner, or an `offset` that does not equal the staged size, is refused. `confirm=<name>` is required when the target already exists. `413` when the whole upload would exceed the 32 GiB cap |
| DELETE | `/api/virt/images/upload?pool=&name=&owner=` | Abandon this client's upload session and delete its staged `.part` file. Only the session owner may cancel (409 otherwise); an already released/absent session is an idempotent `200` |
| POST | `/api/virt/images/import` | Server-side URL import → `202`; body `{pool,name,url,sha256?,confirm?}` (`confirm` = the name to replace an existing file); the SSRF guard lives in the supervisor; errors surface in the listing |
| DELETE | `/api/virt/images/{name}?pool=` | Delete a library file (409 while a running/starting VM attaches it) |
| GET | `/api/ws/vm/{name}/vnc` | Console: plain GET = preflight (`vncPort`, per-boot `vncPassword`, `ready to attach`; 409 while stopped); websocket upgrade = RFB bridge to QEMU's loopback VNC (origin must be exactly the HTTPS request `Host`, per-VM attach rate limit, session caps like `/api/ws/exec`); audited begin/end and 503 while the audit log is degraded |

### File browser and share links (`FR-FILE`/`FR-LINK`)

The `/files` UI (FR-FILE-15) is implemented in `ui/src/lib/files/api.ts` and
exercised with a mocked Playwright suite (`ui/tests/files.spec.ts`). The
`/api/files/*` backend is implemented (A2, FR-FILE-08) and `/api/share-links/*`
is implemented (B1, FR-LINK-08). All `/api/files/*` routes are signed-in
baseline; MCP tokens have no POSIX identity and are refused with `403`.
`/api/share-links/*` is baseline: users list/revoke their own links, admins
see/revoke all (the list response adds `owner` for admins), creation is refused
while the feature is disabled or audit is unavailable, and `/s/*` is served by
the isolated listener below. All file mutations, link creation and revocation
are audited;
the upload chunk route is deliberately excluded (begin/commit/cancel are the
audited upload events), and an unavailable audit log refuses every other
mutation fail-closed. See [files.md](files.md) for the broker behavior and
failure semantics.

| Route | Methods | Notes |
| --- | --- | --- |
| `/api/files/roots` | GET | Visible readable datasets as a JSON array: `{dataset, name, datasetName?, locked?, writable?, scope?: "cloud"\|"local", indexingEnabled, askAvailable, askConsentRequired, askUnavailableReason}` (`dataset` is the dataset GUID used by every file route, FR-FILE-04/05; `scope` drives the FR-RAG-05 Cloud/Local badge; `askAvailable` is true only when indexing is enabled, an enabled answer connection/model is configured and its cloud consent (if cloud) matches, FR-RAG-18; otherwise `askUnavailableReason` is `indexing_disabled`, `no_answer_model`, `answer_provider_unavailable` or `consent_required` and `askConsentRequired` flags the consent case) |
| `/api/files/list` | GET | Paged list: `?dataset=&path=&offset=&limit=` → `{entries, total, offset, limit}`; each entry is `{name, path, kind: "file"\|"dir"\|"symlink"\|"other", size, mtime, mime?, previewable?, target?}` |
| `/api/files/stat` | GET | `?dataset=&path=` → one entry object |
| `/api/files/download` | GET | `?dataset=&path=`; streams a file, or a ZIP64 archive for a folder, with `Range`, `ETag` and backpressure (FR-FILE-09) |
| `/api/files/preview` | GET | `?dataset=&path=`; inline only for raster images, audio, video, PDF and `text/plain`, with `nosniff` and a sandboxing CSP; HTML and SVG always download (FR-FILE-14) |
| `/api/files/mkdir` | POST | `{dataset, path, name}` creates a folder under `path` |
| `/api/files/rename` | POST | `{dataset, path, name}` renames in place |
| `/api/files/move` `/copy` | POST | `{dataset, path, to: {dataset, path}}` where `to.path` is the destination path including the name; responds `{ok:true}` or `202 {jobId}` for cross-dataset cancellable jobs (FR-FILE-12) |
| `/api/files/delete` | POST | `{dataset, path}` moves the entry to the dataset trash; never falls back to permanent deletion (FR-FILE-13) |
| `/api/files/trash` | GET | JSON array of `{id, dataset, name, originalPath, kind, size, deletedAt}` |
| `/api/files/trash/restore` | POST | `{dataset, id}` restores one trash entry to its original path |
| `/api/files/trash/empty` | POST | `{}` (or `{dataset}` for one dataset) permanently empties the trash |
| `/api/files/upload/begin` | POST | `{dataset, path, name, size, overwrite?, sessionId?}` → `{sessionId, offset, chunkSize, size?}`; passing the existing `sessionId` resumes at the server offset (FR-FILE-10) |
| `/api/files/upload/{sessionId}/chunk` | PUT | `?offset=` with `application/octet-stream` body (≤8 MiB chunks); exact method/path binary-body exemption for file uploads, with the FR-VMT image upload route the only other exemption (FR-FILE-11) |
| `/api/files/upload/{sessionId}/commit` | POST | `{overwrite?}` fsyncs and renames; returns `409` when the destination exists and `overwrite` is not set |
| `/api/files/upload/{sessionId}` | DELETE | Cancels the upload session |
| `/api/files/jobs` | GET | Caller's move/copy jobs |
| `/api/files/jobs/{id}` | GET, DELETE | Job status `{id, kind, state: "running"\|"succeeded"\|"failed"\|"cancelled", progress?, error?}` / cancellation |
| `/api/v1/files/*` (internal broker) | POST, GET, PUT, DELETE | Broker-side operations under `FILES_TOKEN`; not exposed outside the cluster (`docs/files.md`) |
| `/api/v1/index/*` (internal broker) | POST | Per-dataset dry-scan, sync, pending chunks, vectors, status, internal search, delete and model-change build/start/swap/discard under `FILES_TOKEN`; `/search` requires `uid`, fuses keyword/vector results per dataset with RRF, and re-opens every hit in that user's worker before returning it; never exposed outside the cluster (`docs/files.md`) |
| `/api/share-links` | GET | JSON array of the caller's links (admins see all): `{id, name, dataset, path, kind: "file"\|"folder", createdAt, expiresAt, downloads, maxDownloads?, hasPassword?, owner?}`; never includes a URL/token |
| `/api/share-links` | POST | `{dataset, path, expiresInDays?, password?, maxDownloads?}` → `{link, url}`; the URL/token (256 bits, 64 lowercase hex) is returned once and never again (FR-LINK-04); default expiry 7 days, capped by the admin maximum (default 90), Argon2id password (4–256 characters), optional download limit; `503` while share links are disabled or audit is unavailable |
| `/api/share-links/{id}` | DELETE | Revokes one link (own link, or any link for an admin; otherwise `404`) |

#### Share link listener (`/s/*`, port `:8081`)

`naslos-api` opens a second isolated listener (`:8081`, `SHARE_LINKS_LISTEN`)
whose router mounts only `/s/*`: `GET /s/{token}` (small server-rendered HTML
landing or password form), `POST /s/{token}` (form-encoded or JSON `password`,
sets an HttpOnly/Secure/SameSite=Lax cookie scoped to `Path=/s/{token}`) and
`GET /s/{token}/download` (file or folder ZIP64 stream via the broker with the
bound `expectedInode`/`expectedDevice`, Range/If-None-Match/If-Range
forwarded). There are no `/api` routes, no SPA and no auth middleware on this
listener; unknown paths and every link failure return the same generic `404`
HTML with `Cache-Control: no-store`, `Referrer-Policy: no-referrer`,
`X-Robots-Tag: noindex, nofollow`, `nosniff`, CSP and `X-Frame-Options: DENY`.
Every access re-resolves the dataset GUID and the creator through the broker;
a disabled creator, lost permission, locked dataset, expiry, revocation,
download-limit exhaustion or replaced inode all return that 404. Per-IP and
per-link rate limits (`60`/`120` per minute), password backoff after 5 failed
attempts and a global 4-download semaphore answer `429` with `Retry-After`.
Downloads count on the first byte served (not 304/416); a `Range` request with
the session cookie does not count again.

The LAN/NetBird route `https://<naslos host>/s/<token>` is chart-rendered and
targets `:8081` behind a LAN+NetBird `ipAllowList`, `strip-client-identity` and
the share security headers, with no Authelia bypass added to `/api`. Public
reach (`https://share.<domain>/s/<token>`) is API-rendered at runtime in the
apps namespace (wildcard TLS Secret, identity headers stripped, security
headers, no auth/ipAllowList) and its CNAME follows the domain's public app
records with FR-DNS-09 ownership/conflict rules; it is off until an admin
enables `shareLinks.publicReach` in `PUT /api/system/settings`.

### Static assets

| Method | Path | Description |
| --- | --- | --- |
| GET | `/` | The `naslos-ui` deployment serves the SPA; `naslos-api` serves no static files |

### MCP

The MCP endpoint is a separate surface (not under `/api`): Streamable HTTP at
`/mcp`, guarded by scoped bearer tokens instead of Authelia. Its settings
routes are ordinary owner routes:

| Method | Path | Description |
| --- | --- | --- |
| GET | `/api/mcp` | Endpoint state: `enabled`, `endpointUrl`, `tokens` (no hashes), `recentCalls` (§3.14) |
| PUT | `/api/mcp` | `{enabled}` — toggle the endpoint |
| POST | `/api/mcp/tokens` | `{name, scope, expiresInDays?}` — create a token; the plaintext is in this response only |
| DELETE | `/api/mcp/tokens/{id}` | Revoke a token |

### AI model connections and dataset indexing (FR-RAG-01…15/21, C1/C2)

Admin-only model-connection management for per-dataset search and answers. The
API key is write-only and lives in a Kubernetes Secret in `naslos-keys`; no
response, export, log or audit record contains it. MCP tokens are refused with
`403` on every route here, and saves/deletes/tests are audited. Details,
presets and egress policy: [search.md](search.md).

| Method | Path | Description |
| --- | --- | --- |
| GET | `/api/ai/connections` | `{connections:[…], presets:[…]}` — metadata plus `hasApiKey`, `scope:"cloud"\|"local"` and a private-HTTP `warning`; presets carry defaults and docs URLs |
| POST | `/api/ai/connections` | Create (`201 {connection}`). Body: `{name, provider, baseUrl, embeddingModel?, embeddingDimension?, answerModel?, privateNetwork?, enabled?, apiKey?}`; at least one model is required |
| PUT | `/api/ai/connections/{id}` | Update. Blank/omitted `apiKey` keeps the stored Secret; `clearApiKey:true` removes it; sending both is `400` |
| DELETE | `/api/ai/connections/{id}` | Delete metadata and the managed key Secret |
| POST | `/api/ai/connections/test` | Test a form draft (same body plus optional `id`); a blank `apiKey` with `id` reuses the stored Secret |
| POST | `/api/ai/connections/{id}/test` | Test the saved connection |

Test response (`200` even when a provider check fails):

```json
{
  "ok": false,
  "error": "Embeddings: embedding dimension mismatch: expected 1536, provider returned 768",
  "embeddings": {
    "configured": true, "ok": false, "model": "text-embedding-3-small",
    "expectedDimension": 1536, "actualDimension": 768,
    "code": "dimension_mismatch", "error": "embedding dimension mismatch: expected 1536, provider returned 768"
  },
  "answer": { "configured": false, "ok": true }
}
```

Failure codes: `dimension_mismatch`, `auth` (HTTP 401/403), `provider_status`
(other non-2xx; body discarded), `blocked_address` (egress/redirect policy),
`unreachable`, `invalid_response`. Invalid URLs/private opt-in on a cloud preset
and malformed bodies are `400`; an unknown id is `404`; a missing Kubernetes
client when a key must be stored/read is `503`. Provider error bodies, prompts,
answers and keys are never returned by the API or logged.

Validation: `provider` is one of `openai`, `mistral`, `gemini`, `openrouter`,
`ollama`, `custom`; `privateNetwork` is allowed only for `ollama`/`custom`;
`baseUrl` has no userinfo/query/fragment and no `.`/`..` path segments;
`embeddingDimension` is 1–65536 and required with an embedding model (must be
absent/`null` without one). Cloud URLs require HTTPS on 443; private paths are
limited to `networkPolicy.nodeCIDR` or a Service in a Naslos app namespace.

#### Per-dataset indexing settings (FR-RAG-05/06/15, C2)

All routes are admin-only, refuse MCP tokens with `403`, and are audited (the
dataset GUID or name in the path is the audit target). Responses never include
an API key. Settings are stored in `node-settings.json` schema v9 under
`ai.datasets[]` (see [search.md](search.md#node-settings-migration-and-rollback)).

| Method | Path | Description |
| --- | --- | --- |
| GET | `/api/ai/datasets` | `{datasets:[…], connections:[…], ocrLanguages:[{code,label,default}], defaults}`; each dataset has `{dataset, guid, name, displayName, encrypted, encryptedWarning, readOnly, enabled, scope, settings:{enabled, embeddingConnectionId, embeddingModel, answerConnectionId, answerModel, ocrLanguages, excludedFolders, maxFileBytes, monthlyTokenCap, cloudConsent, answerCloudConsent, provider, providerLabel, consentRequired, answerConsentRequired}, runtime:{phase, reason, backoffUntil, consecutiveFailures, alertSent, building, lastScanAt, lastSuccessAt, lastError}, index: <status|null>, statusError}` |
| GET | `/api/ai/datasets/{id}` | One dataset view (`id` = dataset GUID or name) |
| PUT | `/api/ai/datasets/{id}` | Save the full settings body `{enabled, embeddingConnectionId, embeddingModel, answerConnectionId, answerModel, ocrLanguages, excludedFolders, maxFileBytes, monthlyTokenCap, acceptCloudConsent, deleteIndex}`. Enabling requires an enabled connection with an embedding model/dimension; `400` on validation errors; `409 {consentRequired:true, provider, providerLabel, dataset, datasetGuid, error}` when a cloud embedding provider needs consent, or `409 {consentRequired:true, answerConsentRequired:true, answerProvider, answerProviderLabel, provider, providerLabel, dataset, datasetGuid, error}` when a cloud answer provider needs its own consent (`acceptCloudConsent:true` records both `cloudConsent` and `answerCloudConsent` as needed); `409` for a read-only dataset; `deleteIndex:true` deletes the index after saving (when disabling) |
| POST | `/api/ai/datasets/{id}/dry-scan` | Optional `{excludedFolders, maxFileBytes, ocrLanguages}` preview → `{files, totalBytes, extractableFiles, nameOnlyFiles, tooLargeFiles, excludedEntries, estimatedTokens, encrypted, encryptedWarning, readOnly, readOnlyRefused}`. Never includes or shows a price |
| POST | `/api/ai/datasets/{id}/rescan` | Queue an immediate rescan (`202 {status:"queued"}`), `409` if disabled |
| DELETE | `/api/ai/datasets/{id}/index` | Delete the dataset's index (`{deleted:true, dataset:<view>}`); files are untouched |

`scope` is derived from the selected embedding connection (`cloud` or
`local`). Cloud consent names provider and dataset, is bound to that provider
and dataset, is recorded as an `ai.index.consent` audit record (provider,
connection id, dataset name/GUID, acceptedAt), and changing provider asks
again. `index` mirrors the internal status (counts, `chunkCap`, `capReached`,
`tokensThisMonth`, `needsRebuild`, `corruptRecovered`, `building`,
`keywordAvailable`, `semanticAvailable`, `fallback`). Internal broker routes
`/api/v1/index/*` are **not** public API; only `naslos-api` calls them under
`FILES_TOKEN`.


### Search and cited Ask (FR-RAG-16…21, C3)

Signed-in baseline (`naslos_users`, operators, read-only, admins); MCP tokens
are refused with `403` (no POSIX identity). Full behavior, prompt-injection
hardening and UI contract: [search.md](search.md#c3-status-search-permissions-and-cited-ask).

| Route | Notes |
| --- | --- |
| `POST /api/search` | Body `{query, dataset?, limit?, offset?}` (unknown fields rejected; 16 KiB max). `dataset` empty/omitted = all readable datasets; an explicit dataset must be in the caller's worker-probed readable roots or the route returns generic `404 dataset not found`. `query` 1–512 chars; `dataset` ≤256 chars; `limit` 1–50 (default 10); `offset` 0–400. Returns `{query, scope:"dataset"\|"all", hits:[…], datasets:[…], notices:[…], offset, limit, hasMore}`; hits contain `{dataset, datasetName, displayName, scope?, path, kind:"keyword"\|"name"\|"semantic"\|"hybrid", snippet, score}`. Every hit was re-opened by the caller's broker worker; hidden hits are skipped and no hidden-hit count/total is returned. Per-dataset RRF merges keyword and vector results; all-readable scope interleaves per-dataset rankings and caches the query embedding per `(connection, model, dimension)` so datasets sharing a model make one provider call. Cloud embedding connections require FR-RAG-06 consent covering the provider + dataset (else keyword fallback + `consent_required`). Notices: `indexing_disabled`, `index_not_built`, `index_corrupt`, `index_rebuilding`, `cap_reached` (warning only; semantic search still works), `model_mismatch`, `provider_unavailable`, `consent_required`, `semantic_unavailable`, `index_unavailable`. Provider outage returns keyword hits + `provider_unavailable`. Validation `400`; malformed/binary body `400`; rate limit `429` with `Retry-After: 60`; broker/identity failure propagates `403`/`503`; `404` for unreadable explicit dataset. The internal broker search route requires `uid`, aligns offset 0–400/page 1–500/candidate ceiling 2000, deduplicates before limiting, and reports raw candidate exhaustion explicitly. |
| `POST /api/search/ask` | One dataset only. Body `{dataset, question, history?: [{role:"user"\|"assistant", content}]}` (unknown fields rejected; 64 KiB max; question 1–2000 chars; ≤10 history turns, each ≤4000 chars, total ≤20 000). The explicit dataset must be worker-readable (`404` otherwise). Returns `text/event-stream` (`Cache-Control: no-store`, `X-Accel-Buffering: no`): `event: meta` (`{dataset, datasetName, displayName, provider, providerLabel, connectionId, model, scope, citations:[{index, dataset, datasetName, displayName, path, kind, snippet, scope?}], notices}` — `scope` is the answer provider's scope), `event: delta` (`{text}` chunks), `event: done` (`{finishReason:"stop"}`), or `event: error` (`{code, error}` generic, no key/provider body). Retrieval uses the same permission-checked search with the question clamped to 1024 chars for the broker (the full question reaches the answer model) and a 5-hit limit; only worker-permitted passages are sent to the model; no server chat history; zero passages streams a fixed "documents do not contain enough information" answer without calling the model. Cloud answer providers require FR-RAG-06 consent covering the provider + dataset (`/api/files/roots` sets `askAvailable:false`, `askConsentRequired:true`, `askUnavailableReason:"consent_required"` while missing). `409 {error, code:"no_answer_model"}` when no answer model is configured; `409 {code:"indexing_disabled"}` when indexing is off; `409 {code:"consent_required"}` for missing/mismatched cloud answer consent; `503 {code:"provider_unavailable"}` for invalid/unavailable provider/key; `503 {code:"audit_unavailable"}` when the question audit record cannot be written. Streaming has no total body deadline but a 30 s header wait and 120 s per-chunk idle limit; a client disconnect cancels the provider stream. |

Both routes are audited by the generic middleware (`search.create`,
`search.ask.create`); Ask also writes an explicit `search.ask.question` record
with dataset, provider, connection id, model and scope, sharing the route
audit's request id, route template, peer and user agent — never the question,
answer, history or passages. Rate limits are per-user process-local buckets:
`SEARCH_RATE_LIMIT_PER_MINUTE` (default 60) and
`SEARCH_ASK_RATE_LIMIT_PER_MINUTE` (default 20); over-limit returns `429` with
`Retry-After: 60`. Validation runs before the rate limit.

### Audit trail (admin-only)

| Method | Path | Description |
| --- | --- | --- |
| GET | `/api/audit` | Bounded query: `from`, `to` (RFC 3339), `actor`, `action`, `outcome`, `limit` (default 100, max 1000). Returns `{records, count, firstSeq, lastSeq, truncated}`; records omit secrets, bodies, query strings and headers |
| GET | `/api/audit/verify` | Re-verify the retained SHA-256 chain: `{ok, firstSeq, lastSeq, firstHash, lastHash, records, errors}`. Also runs at startup |
| GET | `/api/audit/export` | JSONL export for the same filters (default and max 50 000 records) as an attachment; the export itself is audited |

There is no `PUT`/`PATCH`/`DELETE` audit route: the log is append-only, and
retention prunes only the oldest sealed segments while writing an
`audit.retention.prune` record. The UI viewer is `[OPEN]` (Phase 5).

See [mcp.md](mcp.md) for the client-facing guide (scopes, the `confirm`
rule, client configuration).

## naslos-agent routes (host-level)

| Method | Path | Description |
| --- | --- | --- |
| GET | `/health` | Agent health |
| GET | `/api/v1/pools` | `zpool list` plus each active pool's member `disks` and `topology` (`mirror`/`raidz1`/`raidz2`/`raidz3`/`single`, derived from `zpool status -L`; mixed data-vdev classes report empty topology; every slash-free leaf other than `.`/`..` (including numeric/zvol/kernel-shaped names) is probed across `/dev/disk/*`, `/dev/mapper` and `/dev` to strict kernel nodes first, literal ambiguity fails closed, and only unresolved bare numeric GUIDs/zvols/relative dataset rows/vdev-group names/synthetic labels are skipped). `?strict` accepts `true`/`1`/`yes` (fail instead of returning a pool whose status/member read failed or whose member list is empty, mapped to `502` with a sanitized failure reason; used by disk guards and guided setup) or `false`/`0`/`no`/absent (best-effort); any other value is `400` |
| POST | `/api/v1/pools` | Create pool `{name, topology, disks, options}` |
| GET | `/api/v1/pools/{name}` | Structured health data (device tree, IO stats, scan, errors) |
| GET | `/api/v1/disks/health` | Per-whole-disk SMART (read-only, `-n standby`) + ZFS vdev state/errors. Requires the agent bearer token; SMART unavailable is a 200 with `smartctlAvailable:false` |
| POST | `/api/v1/disks/selftest` | Start a SMART self-test: `{device, kind:"short"\|"long", skipStandby?}`. The device is validated as an existing whole disk and the kind is a closed enum; a standby disk with `skipStandby` returns `{started:false, skippedStandby:true}` (FR-DHK-07) |
| GET | `/api/v1/disks/selftest?device=<path>` | Read the self-test log (`smartctl -l selftest -j`): `{available, inProgress, remainingPercent?, entries:[{kind,status,passed,hours?,result}], message}` (FR-DHK-07) |
| DELETE | `/api/v1/pools/{name}` | Destroy pool; the agent requires `confirm=<name>` |
| GET | `/api/v1/pools/import` | List pools available for import (`zpool import` dry-run), with member `disks` and `topology` parsed from the config tree (headerless import rows, aux groups classified by children and never determine topology; every slash-free leaf other than `.`/`..` (including numeric/zvol/kernel-shaped names) is probed across `/dev/disk/*`, `/dev/mapper` and `/dev` to strict kernel nodes first, literal ambiguity fails closed, and only unresolved bare numeric GUIDs/zvols/relative dataset rows/vdev-group names/synthetic labels are skipped; mixed data-vdev classes fail closed as empty topology) |
| POST | `/api/v1/pools/import` | Import pool(s): `{"name":"tank"}` or `{"all":true}`; `force:true` requires `confirm` equal to the name (or `all`). Always `zpool import -N`, then remap + mount |
| GET/POST | `/api/v1/datasets/{pool}` | List / create dataset. A create may carry `key` (32 raw bytes in the JSON body) with `encryption`+`keyformat=raw`; the agent writes a 0600 tmpfs keyfile, creates and verifies the exact dataset, and removes the file. With `keyformat=passphrase` the body carries `passphrase`; the agent feeds it to `zfs create` on stdin (`keylocation=prompt`) and writes no keyfile. Neither key nor passphrase is logged, echoed or put in argv |
| GET/POST | `/api/v1/encryption/status/{dataset}`, `/api/v1/encryption/unlock`, `/api/v1/encryption/lock` | Read `encryption`/`keystatus`/`encryptionroot`/`keyformat`/`mounted`; load a key (`{dataset, key}`) or a passphrase (`{dataset, passphrase}`, fed to `zfs load-key` on stdin); unload it (`{dataset}`). Refuses to lock a mounted dataset or descendant |
| GET/POST/PUT/DELETE | `/api/v1/zvols` | List (`?pool=`, rows carry `encryption`/`encryptionRoot` so replication can see encrypted volumes in one call), create `{name, size, options}`, resize `{size}` (`?name=`) or destroy (`?name=&confirm=`) a zvol. Property surface is `volblocksize` + `compression` only (FR-ZVOL) |
| GET/POST/DELETE | `/api/v1/snapshots/{dataset}` | List (`?paths=true` returns full `dataset@snap` paths), create (`{name, recursive}`), destroy one (`?name=`) |
| GET/PUT | `/api/v1/snapshot-properties/{dataset}` | List snapshots as `{path, schedule}` from `user:naslos:schedule` / record the owner (`{name, schedule, recursive}`). Only that fixed property; the value is validated and argv-only (FR-STO-10) |
| GET | `/api/v1/snapshot-details/{dataset}` | Snapshots with exact `usedBytes`/`referencedBytes`, holds, clones and schedule ownership (FR-STO-18/19) |
| POST/DELETE | `/api/v1/snapshot-holds` | Hold `{dataset,name,tag}` / release (`?dataset=&name=&tag=`); validated tag, argv-only (FR-STO-18) |
| POST | `/api/v1/snapshot-clone` | Clone `{dataset,name,target}` in the same pool; strict target validation (FR-STO-20) |
| POST | `/api/v1/dataset-promote` | Promote a clone `{dataset}` (FR-STO-20) |
| PUT | `/api/v1/datasets/{dataset}` | Set the editable dataset properties `{options}` (FR-STO-17). The same allow-list runs in the agent |
| POST | `/api/v1/rollback/{dataset}` | `{name, destroyNewer?}`; a rollback refuses newer schedule-owned, held or cloned snapshots (FR-STO-19) |
| GET/PUT/DELETE | `/api/v1/quotas/{dataset}` | Per-user/per-group quotas by **numeric** POSIX id (the host has no NSS/LDAP): GET `{dataset, users:[{id, usedBytes, quotaBytes}], groups:[…]}` from `zfs userspace`/`groupspace`; PUT `{kind:"user"\|"group", id, bytes}` → `zfs set userquota@/groupquota@<id>=<bytes>`; DELETE `?kind=&id=` → `…=none`. Run as argv, never a shell string (FR-QUO) |
| POST | `/api/v1/pools/{pool}/scrub` | Start `zpool scrub <pool>` (pool name validated; no other arguments) |
| POST/DELETE | `/api/v1/pools/{pool}/log` | Add one disk as a separate log vdev `{disk, force?}` (`zpool add <pool> log <disk>`) or remove a plain log `{disk}` (`zpool remove`, FR-STO-15). One logs group; a whole `mirror-N` log is refused on removal. Applies the whole-disk/ownership/mount guards and refuses while a RAIDZ expansion or scan runs |
| POST/DELETE | `/api/v1/pools/{pool}/cache` | Add one disk as an L2ARC cache vdev `{disk, force?}` (`zpool add <pool> cache <disk>`) or remove a cache member `{disk}` (`zpool remove`). Enforces disk-in-use, RAIDZ-expansion, and cache-group-only membership guards |
| GET/PUT | `/api/v1/zfs/arc` | Read current ARC `size`/`c_max`, configured `/sys/module/zfs/parameters/zfs_arc_max`, and host `MemTotal`, or update `zfs_arc_max` (`{maxBytes}`; `0` for auto, or `>= 256 MiB` leaving `>= 1 GiB` host headroom) |
| POST | `/api/v1/pools/{pool}/replace` | Replace a failed member `{old, new?, force?}` (`zpool replace`; FR-STO-16). `old` must be a member from `zpool status`; empty `new` replaces in place; a free whole disk or a same-pool spare is accepted. Refuses while a RAIDZ expansion runs. (The API applies the FR-STO-08 disk-selection/wipe guard before calling this route.) |
| POST | `/api/v1/pools/{pool}/offline` | Take a member offline `{disk, temporary?}` (`zpool offline`; FR-STO-16). A spare, the only stripe disk, the last usable mirror/raidz leg and the only disk of a single-disk special/log/dedup group are refused |
| POST | `/api/v1/pools/{pool}/online` | Bring a member online `{disk, expand?}` (`zpool online`; FR-STO-16) |
| POST | `/api/v1/pools/{pool}/attach` | Attach a disk to a mirror `{vdev?, disk, force?}` (`zpool attach`; FR-STO-16). The target is resolved from `zpool status`; a RAIDZ vdev is refused. Refuses while a scrub/resilver/expansion runs |
| POST | `/api/v1/pools/{pool}/detach` | Detach a mirror member `{disk}` (`zpool detach`; FR-STO-16). Only a top-level mirror member is accepted; the last usable leg is refused. Refuses while a scrub/resilver/expansion runs |
| GET | `/api/v1/zfs/send/{dataset}?to=&from=&raw=&estimate=` | Stream a `zfs send` (or report its size with `estimate=true`) |
| POST | `/api/v1/zfs/receive/{dataset}?force=&confirm=&raw=` | Stream a restore into `zfs receive -u -x mountpoint,canmount,sharenfs,sharesmb`. `force=true` requires `confirm=<dataset>` and is refused when the destination has a foreign snapshot or child dataset. `raw=true` accepts an `x-naslos-unlock-key` header (64 hex chars) and loads that key before the mount; a key without `raw=true`, or together with `force=true`, is refused with `400`. After success the agent sets `/var/mnt/<pool>/…` and mounts it |
| GET | `/api/v1/zfs/snapshots/{dataset}` | Snapshots as `{dataset, name, guid, created}` (the owning dataset matters for recursive listings; the GUID is how an incremental base is found) |

## Environment variables (`naslos-api`)

| Variable | Default | Description |
| --- | --- | --- |
| `LDAP_HOST` | `naslos-openldap` | LDAP server hostname |
| `LDAP_PORT` | `636` | LDAPS port |
| `LDAP_BASE_DN` | `dc=naslos,dc=local` | Base DN |
| `LDAP_BIND_DN` | `cn=naslos-service,ou=services,dc=naslos,dc=local` | Service bind DN |
| `LDAP_BIND_PASS_FILE` | — | File holding the service-account password (mounted from `naslos-openldap`/`service-password`). **Required** when identity is enabled: there is no inline `LDAP_BIND_PASS` fallback (it was inherited by forked `helm`/`kubectl`/`talosctl`/`git`). `LDAP_CA_CERT` is required when `LDAP_USE_TLS=true` |
| `LDAP_USE_TLS` | `true` | Use LDAPS |
| `LDAP_CA_CERT` | — | Path to CA cert for LDAPS verification |
| `EXTERNAL_DIRECTORY_ENABLED` | `false` | Validate an optional external LDAP source (FR-EXT phase 1). Disabled by default; it does not participate in authentication yet |
| `EXTERNAL_DIRECTORY_PROVIDER` | `ldap` | Provider type; `ad` is rejected until phase 2 |
| `EXTERNAL_DIRECTORY_HOST` | — | External LDAP hostname/IPv4 (no scheme/port/path) |
| `EXTERNAL_DIRECTORY_PORT` | `636` (TLS) / `389` | External LDAP port |
| `EXTERNAL_DIRECTORY_BASE_DN` | — | External base DN |
| `EXTERNAL_DIRECTORY_BIND_DN` | — | External service bind DN |
| `EXTERNAL_DIRECTORY_BIND_PASS_FILE` | — | File holding the external bind password; the chart mounts a Secret. There is no inline fallback |
| `EXTERNAL_DIRECTORY_USER_SEARCH_BASE` | base DN | User search base (must be inside the base DN) |
| `EXTERNAL_DIRECTORY_GROUP_SEARCH_BASE` | base DN | Group search base (must be inside the base DN) |
| `EXTERNAL_DIRECTORY_UID_ATTRIBUTE` | `uid` | Login-name attribute |
| `EXTERNAL_DIRECTORY_UID_NUMBER_ATTRIBUTE` | `uidNumber` | POSIX uid attribute |
| `EXTERNAL_DIRECTORY_GID_NUMBER_ATTRIBUTE` | `gidNumber` | POSIX gid attribute |
| `EXTERNAL_DIRECTORY_GROUP_MEMBER_ATTRIBUTE` | `member` | Group-member attribute |
| `EXTERNAL_DIRECTORY_USE_TLS` | `true` | LDAPS for the external source; plaintext is refused off loopback |
| `EXTERNAL_DIRECTORY_CA_CERT` | — | CA bundle path; required when external TLS is on |
| `TRAEFIK_CIDR` | `10.244.0.0/16` | Comma-separated CIDRs trusted for auth headers (the cluster pod CIDR Traefik sources from); the `X-Naslos-Proxy-Secret` is the actual proof of the proxy hop |
| `NASLOS_NAMESPACE` | — | Namespace injected by the Helm chart |
| `KUBECONFIG` | — | Path to kubeconfig (default: in-cluster) |
| `BUDDY_NAME` | `naslos` | Name this instance reports to backup peers |
| `NODE_SETTINGS_PATH` | `/var/lib/naslos/node-settings.json` | Versioned API-owned node settings (D1; schema v9). Buddy receive enablement/dataset, UPS/SMART/DR settings, first-run setup state, the server display name/timezone, the secret-free NetBird `remoteAccess` section, the secret-free `ai` model-connection metadata + per-dataset indexing settings/cloud consent, and `shareLinks` live here and survive a web upgrade (API keys are Secrets, never here; see [search.md](search.md) for v9 rollback) |
| `SHARE_LINKS_LISTEN` | `:8081` | Isolated share-link listener address (only `/s/*`; FR-LINK-01) |
| `SHARE_LINKS_PORT` | `8081` | API service port rendered into the public `share.<domain>` route |
| `SHARE_LINKS_API_SERVICE` | `naslos-api` | API Service name rendered into the public share route |
| `SHARE_LINKS_CONFIG` | `/var/lib/naslos/share-links.json` | Share-link records + owned public DNS state on the state volume (atomic write mode 0600; corrupt store copied aside and failed closed) |
| `ACCOUNT_PREFERENCES_PATH` | `/var/lib/naslos/account-preferences.json` | Per-user Easy/Advanced interface preference keyed by uid (FR-EASY-03); falls back to `setup.defaultMode` |
| `NASLOS_BUDDY_POOL_HOST_ROOT` | `/var/mnt` | Host path of the ZFS pools root. A receive dataset must be a child of it |
| `NASLOS_BUDDY_MOUNT_ROOT` | `/pools` | In-pod mount of that root (fixed read-write hostPath, `HostToContainer`); the API maps a validated dataset's mountpoint here and enforces the subpath. The pod also carries group 10000, so this mount can write every share dataset (accepted residual; docs/buddy-backup.md) |
| `NASLOS_BUDDY_SEED_ENABLED` | `false` | Migration seed only: read on first start when `node-settings.json` does not exist, then ignored. A web upgrade seeds from the current release instead |
| `NASLOS_BUDDY_SEED_RECEIVE_HOST_PATH` | unset | Migration seed only: the legacy `buddy.receiveHostPath`, used once to seed the settings file. The dataset name is resolved through the agent, not path arithmetic |
| `BUDDY_PEERS` | `/var/lib/naslos/buddy-peers.json` | Authorized-keys registry for backup peers |
| `BUDDY_ENROLL_TOKEN` | — | One-time token that lets a peer authorize its own key (from the `naslos-buddy` Secret) |
| `PROXY_SHARED_SECRET` | — | **Required.** Shared secret Traefik's `proxy-identity` middleware injects; the API refuses to start without it (from the `naslos-proxy` Secret, key `secret`). There is no opt-out |
| `AGENT_TOKEN` | — | **Required.** Bearer token sent to the agent on every request but `/health` (from the `naslos-agent` Secret, key `token`) |
| `BUDDY_IDENTITY` | `/var/lib/naslos/buddy-identity.json` | This instance's key material (private key + KEK); created on demand |
| `BUDDY_SCHEDULES` | `/var/lib/naslos/buddy-schedules.json` | Scheduled backups (interval cadence, catch-up on startup) |
| `CLOUD_DESTINATIONS` | `/var/lib/naslos/cloud-destinations.json` | Cloud destination records (never credentials; the Secret name is internal) |
| `CLOUD_SCHEDULES` | `/var/lib/naslos/cloud-schedules.json` | Cloud backup schedules and per-destination results |
| `CLOUD_SEQUENCES_DIR` | `/var/lib/naslos/cloud-sequences` | Transient send resume state and the per-source published-sequence anchor |
| `CLOUD_SCHEDULER_INTERVAL_MS` | `60000` | Cloud scheduler tick |
| `CLOUD_FULL_EVERY` | `30` | Start a new full lineage after this many links (also when incrementals reach the base size) |
| `CLOUD_PRIVATE_CIDRS` | — | `cidr:port` allowlist for private S3 endpoints (from `networkPolicy.cloudPrivateEndpoints`) |
| `CLOUD_BLOCKED_CIDRS` | pod + service CIDRs | Always-blocked endpoint ranges; the node IP (`NASLOS_NODE_IP`) is also always refused |
| `AI_PRIVATE_CIDRS` | `networkPolicy.nodeCIDR` | Node CIDR(s) allowed only for an own-server model connection with `privateNetwork: true` (FR-RAG-03) |
| `AI_CLUSTER_CIDRS` | pod + service CIDRs | Cluster ranges always blocked for model connections, except a Service hostname in a Naslos app namespace on the private path |
| `AI_APP_NAMESPACES` | shared/privileged/isolated app namespaces | Naslos app namespaces whose Service hostnames are accepted on the private model path |
| `AI_CLUSTER_DOMAIN` | `cluster.local` | Cluster DNS suffix accepted for Service FQDNs (`svc.ns.svc.<domain>`) |
| `RAG_RESCAN_INTERVAL_SECS` | `3600` | Default hourly per-dataset indexing rescan interval; browser mutations trigger an immediate wake |
| `SEARCH_RATE_LIMIT_PER_MINUTE` | `60` | Per-user per-minute search rate limit (FR-RAG-20); over-limit `429` with `Retry-After: 60` |
| `SEARCH_ASK_RATE_LIMIT_PER_MINUTE` | `20` | Per-user per-minute Ask rate limit (independent bucket; FR-RAG-20) |
| `RAG_MIN_POOL_FREE_BYTES` | `1073741824` | Pause indexing when the dataset's pool free space falls below this threshold |
| `EXTRACTOR_SOCKET` | `/run/naslos-extract/extract.sock` | Unix socket of the unprivileged extractor sidecar (broker) |
| `EXTRACTOR_CLIENT_TIMEOUT_MS` | `90000` | Broker-side timeout for one extractor request |
| `EXTRACTOR_TIMEOUT_MS` | `30000` | Extractor time limit per file |
| `EXTRACTOR_MAX_PAGES` | `500` | Extractor PDF page limit |
| `EXTRACTOR_MAX_PIXELS` | `40000000` | Extractor image pixel limit |
| `EXTRACTOR_MAX_DECOMPRESSION_RATIO` | `100` | Extractor ZIP decompression-ratio limit |
| `EXTRACTOR_MAX_OUTPUT_BYTES` | `4194304` | Extractor text output limit per file |
| `APPS_NAMESPACE` | `naslos-apps` | Namespace user-installed apps run in |
| `DATASET_KEYS_NAMESPACE` | `naslos-keys` | Key-custody namespace: per-dataset encryption key Secrets (FR-ENC-03), cloud-destination credentials (`naslos-cloud-cred-*`), DDNS provider credentials (`naslos-ddns-*`, FR-DNS-04), AI model-connection API keys (`naslos-ai-*`, FR-RAG-02) and the NetBird setup key (`naslos-netbird-setup`, FR-NB-02). The chart grants the API Secret CRUD only there |
| `APPS_PRIVILEGED_NAMESPACE` | `naslos-apps-priv` | Namespace for apps that declare `privileged: true` |
| `APPS_CONFIG` | `/var/lib/naslos/apps.json` | Installed-app records |
| `SOURCES_CONFIG` | `/var/lib/naslos/sources.json` | Configured chart repositories |
| `DOMAINS_CONFIG` | `/var/lib/naslos/domains.json` | Base domains |
| `DDNS_ENABLED` | `true` | Wire the DDNS reconcile loop |
| `DDNS_CONFIG` | `/var/lib/naslos/ddns.json` | Dynamic-DNS entry store |
| `NETWORK_STATE` | `/var/lib/naslos/network.json` | In-flight host-network change record and its previous-config snapshot (`FR-NET`) |
| `REMOTE_ACCESS_STATE` | `/var/lib/naslos/remote-access.json` | In-flight NetBird guarded-apply record, its previous machine-config snapshot, the persisted `nas.<domain>` DNS record ownership state (safe-filtered provider identity, no legacy credentials) and raw-IP Authelia sync state, mode `0600`; never contains the setup key (`FR-NB-04/09/11`) |
| `REMOTE_ACCESS_POLL_SECONDS` | `10` | NetBird status/alert poll interval, clamped to 2–300 seconds; the guarded-apply watchdog runs every 2 seconds inside the `try` window (`FR-NB-08`) |
| `ALERT_WEBHOOK_CONFIG` | `/var/lib/naslos/webhook.json` | Generic webhook alert channel settings (`FR-ALT`, mode `0600`; may hold a bearer token) |
| `ALERT_SMTP_CONFIG` | `/var/lib/naslos/smtp.json` | SMTP/email alert channel settings (`FR-ALT-07`, mode `0600`; may hold the write-only password) |
| `ALERT_SYSLOG_CONFIG` | `/var/lib/naslos/syslog.json` | Syslog forwarding settings (`FR-ALT-09`; no credentials) |
| `ALERT_POLICY_CONFIG` | `/var/lib/naslos/alert-policy.json` | Capacity/quota alert policy and its persisted fired state (`FR-ALT-10/11/12`; mode `0600`) |
| `STORAGE_SCHEDULES` | `/var/lib/naslos/storage-schedules.json` | Snapshot and scrub schedules plus their last/next-run state (`FR-STO-10/11`) |
| `DDNS_PROVIDERS_DIR` | — | Override directory for provider `*.yaml` files |
| `DDNS_IP_SOURCE` / `DDNS_IPV6_SOURCE` | `https://api.ipify.org` / `https://api6.ipify.org` | Public-IP detection URLs |
| `DDNS_IP_SOURCES` / `DDNS_IPV6_SOURCES` | — | Comma-separated source lists (HTTP URLs or `dns:opendns`/`dns:google`) |
| `DDNS_INTERVAL_SECONDS` | `300` | How often the reconciler checks the public IP |
| `DDNS_UPDATE_COOLDOWN_SECONDS` | `300` | Minimum time between successful updates of one record |
| `CHARTS_CACHE_DIR` | `/var/lib/naslos/charts` | Git clone cache (one tree per source/channel) |
| `CHARTS_TTL` | `15m` | Cache freshness before a refresh |
| `IMAGE_CHECK_TTL` | `1h` | Cache lifetime for a registry tag→digest lookup (image update detection) |
| `SOURCES_OFFICIAL_URL` | — | Official chart repository to seed (empty disables) |
| `SOURCES_OFFICIAL_NAME` / `_DISPLAY` / `_AUTH` / `_SECRET` | `naslos` / `NaslosCharts` / `public` / — | Official source fields |
| `NASLOS_DOMAIN` | `naslos.local` | Primary domain app subdomains hang off (always an SSO domain) |
| `SSO_DOMAINS` | primary domain | Comma-separated domains Authelia protects, seeded by the chart. It is a floor: the effective list is this plus the primary plus domains promoted at runtime, and a chart entry cannot be demoted from the UI |
| `APPS_TLS_SECRET` | `naslos-apps-tls` | Fallback TLS Secret name (in the platform apps namespace) when the app's base domain has no domain record; it is referenced, never copied into an app namespace |
| `AUTHELIA_SERVICE` / `AUTHELIA_PORT` | `naslos-authelia` / `80` | Authelia forwardAuth target (FQDN, cross-namespace) |
| `AUTHELIA_SSO_CONFIGMAP` / `AUTHELIA_POD` / `AUTHELIA_NAMESPACE` | `naslos-authelia-sso` / `naslos-authelia-0` / release ns | Where the API writes the SSO fragments and the Authelia pod it deletes on a promotion (the StatefulSet recreates it) |
| `EXPOSURE_LOCAL_ONLY_CIDR` | — | LAN CIDR(s), comma-separated; Local app routes allow only these and Private app routes combine them with the NetBird CIDRs (`FR-NB-15`) |
| `REMOTE_ACCESS_LAN_CIDRS` | `networkPolicy.ingressPluginsCIDR` | LAN CIDR(s) allowed to reach the `nas.<domain>` dashboard route (`FR-NB-10`) |
| `REMOTE_ACCESS_NETBIRD_CIDRS` | `networkPolicy.netbirdCIDR` | NetBird CIDR(s) allowed to reach the `nas.<domain>` and raw-IP dashboard routes and Private app routes (default `100.64.0.0/10`, RFC 6598 CGNAT) (`FR-NB-10/11/15`) |
| `REMOTE_ACCESS_UI_SERVICE` / `REMOTE_ACCESS_UI_PORT` | `naslos-ui` / `ui.service.port` | UI Service target for the API-rendered dashboard route |
| `REMOTE_ACCESS_API_SERVICE` / `REMOTE_ACCESS_API_PORT` | `naslos-api` / `api.service.port` | API Service target for the API-rendered dashboard route |
| `PLATFORM_RELEASE` | release name | Release to exclude from the installed-app list/backfill |
| `NASLOS_RELEASE_PROFILE` / `_VERSION` / `_CHART_VERSION` / `_TALOS_VERSION` / `_SCHEMATIC_ID` / `_KUBERNETES_VERSION` | — | Pack release facts (only an installer-profile release sets them) |
| `NASLOS_API_IMAGE` | — | Running API image, used by the Talos/Kubernetes operation Jobs |
| `SYSTEM_UPDATES_ENABLED` | `true` | Run the daily release check |
| `SYSTEM_UPDATES_SOURCE` | GitHub releases API | Base URL of the release source (a mirror may serve `releases.json`) |
| `SYSTEM_UPDATES_INTERVAL_HOURS` | `24` | Check interval |
| `SYSTEM_UPDATES_CACHE` | `/var/lib/naslos/updates` | Verified pack/check cache |
| `SYSTEM_UPGRADER_SERVICE_ACCOUNT` / `_CONFIGMAP` | `naslos-upgrader` / `naslos-system-operation` | Job identity and status object |
| `SYSTEM_UPGRADER_TALOS_SECRET` / `_STATE_PVC` | `api.talosConfigSecret` / `naslos-shares-config` | Job mounts |
| `SYSTEM_UPGRADER_BACKOFF_LIMIT` / `_TTL_SECONDS` | `3` / `3600` | Job retry/retention |
| `NASLOS_WORKLOAD_NAMESPACE` | `naslos-privileged` | Where the agent/samba/nfs/terminal/vmd/files workloads live |
| `SMB_NETBIOS_NAME` | `shares.discovery.name` | NetBIOS name rendered into `smb.conf` (same identity as mDNS/WSD) |
| `NASLOS_LAN_CIDR` | `networkPolicy.nfsClientCIDR` | Default client restriction for a share with no `allowedHosts` |
| `SHARES_SMB_MULTICHANNEL` | `shares.smb.multichannel` (`true`) | Explicit `server multi channel support = yes|no` in `smb.conf` (FR-SHR-13) |
| `SHARES_CONFIG` | `/var/lib/naslos/shares.json` | Share definitions on the state PVC |
| `VMD_BASE_URL` | `https://naslos-vmd.<workload ns>.svc.cluster.local:9091` | The QEMU supervisor the API pushes desired state to. Absent client (no `VMD_TOKEN`) disables `/api/virt/*` with 503 |
| `VMD_TOKEN` | — | Bearer token the supervisor requires (from the `naslos-vmd` Secret, key `token`) |
| `VMD_CA_FILE` | — | The chart-generated vmd CA, pinned by the API client; **required** for an `https://` `VMD_BASE_URL` (fail closed, PF-M5) |
| `FILES_BASE_URL` | `https://naslos-files.<workload ns>.svc.cluster.local:9092` | The file broker the API sends FR-FILE quiesce/resume hooks to. Absent client (no `FILES_TOKEN`/CA) skips the hooks (legacy tests); a configured broker that cannot be reached fails maintenance with 503 |
| `FILES_TOKEN` | — | Bearer token the broker requires (from the `naslos-files` Secret, key `token`) |
| `FILES_CA_FILE` | — | The chart-generated files CA, pinned by the API client; **required** for an `https://` `FILES_BASE_URL` |
| `VMS_CONFIG` | `/var/lib/naslos/vms.json` | VM records on the state PVC (`api.vmsFile` value) |
| `VIRT_CONSOLE_MAX_SESSION_SECS` / `_IDLE_TIMEOUT_SECS` / `_MAX_SESSIONS` | `14400` / `600` / `4` | Console bridge session caps (`api.virtConsole` values) |

The `naslos-files` broker listens on `:9092` (pod-network only) and reads
`FILES_TOKEN`, `FILES_TLS_CERT`/`FILES_TLS_KEY` (or `FILES_ALLOW_PLAINTEXT=1`),
`FILES_DATASETS_ROOT` (default `/var/mnt`), and the same LDAP variables as the
API (`LDAP_BIND_PASS_FILE`, `LDAP_CA_CERT`; see [files.md](files.md)).

The `naslos-agent` uses `NODE_NAME` (from `spec.nodeName`) and listens on `:9090`.
The `naslos-vmd` supervisor listens on `:9091` (see
[virtual-machines.md](virtual-machines.md) for its own variables:
`VMD_TOKEN`, `VMD_TLS_CERT`/`VMD_TLS_KEY` or `VMD_ALLOW_PLAINTEXT=1`,
`VMD_VNC_FIRST_DISPLAY`/`VMD_VNC_DISPLAYS`, `VMD_RUN_DIR`, the optional
firmware path overrides `VMD_UEFI_CODE`/`VMD_UEFI_VARS` (plain UEFI) and
`VMD_UEFI_SECBOOT_CODE`/`VMD_UEFI_SECBOOT_VARS` (Secure Boot) — each pair must
be set together — and the optional `VMD_SWTPM_BIN` (default `swtpm`) and
`VMD_QEMU_IMG_BIN` overrides).

Disk-health controls:

| Variable | Default | Description |
| --- | --- | --- |
| `DISK_HEALTH_ENABLED` | `true` | Emit per-disk SMART/ZFS notifications (the page still works when false) |
| `DISK_HEALTH_TEMPERATURE_C` | `55` | Warning threshold for a disk temperature above this value |
| `DISK_HEALTH_WEAR_PERCENT` | `80` | Warning threshold for wear at/above this percentage |

Self-test scheduler (API): the weekly/monthly cadence and guards are edited from
Disk Health and stored in the API-owned node settings, not an env var. The
scheduler's own knobs are:

| Variable | Default | Description |
| --- | --- | --- |
| `SMART_SELFTEST_STATE` | `/var/lib/naslos/smart-selftest.json` | Per-disk scheduler state (last results, running test) |
| `SMART_SELFTEST_INTERVAL_SECONDS` | `900` | How often the scheduler checks for a due test |
| `SETUP_DRIVE_CHECK_TIMEOUT_SECONDS` | `600` | Guided storage setup: max seconds to wait for each disk's SMART short test when `POST /api/setup/apply` has `checkDrives:true` (FR-SETUP-06) |
| `SETUP_DRIVE_CHECK_POLL_SECONDS` | `5` | Guided storage setup: how often that drive-check step polls the existing self-test log |

Agent-side SMART controls:

| Variable | Default | Description |
| --- | --- | --- |
| `SMARTCTL_BIN` | `/app/smartctl` | Bundled static smartctl; empty disables SMART (ZFS half remains) |
| `SMARTCTL_TIMEOUT_SECONDS` | `10` | Per-disk smartctl deadline |
| `SMARTCTL_MAX_DISKS` | `64` | Cap on disks probed per scan |

## API flow notes

- The disk wizard calls `POST /api/disks/recommend`, then `POST /api/volumes/zfs`
  (the agent creates the pool; `zfs-service` re-imports on boot).
- To import an existing pool, the UI calls `GET /api/volumes/zfs/import` to discover
  pools on disk, then `POST /api/volumes/zfs/import` with `{"name":"tank"}` to import.
  The agent imports with `-N`, remaps mountpoints to `/var/mnt/<pool>/…`, and mounts
  deliberately; a forced import additionally needs `{force:true, confirm:"tank"}`.
  Pools already imported do not appear in the list.
- The app catalog merges `DefaultValues` with request `values` (request wins)
  before `helm install`; apps install into the `naslos-apps` namespace (a chart
  that declares `privileged: true` installs into `naslos-apps-priv` instead).
  Installing is a background job (FR-APP-18) and the request answers `202`.
- Password changes hit `/api/users/{uid}/password`, which updates LDAP via
  Password Modify (RFC 3062) and returns the NT hash for the Samba sync half
  described in [identity-sso.md](identity-sso.md#shared-password-flow).