# App Catalog & Apps

Apps are discovered from **git-based chart repositories**. The API shells out
to the pinned `git` bundled in the image (see `rust/api/Dockerfile`) to clone
each repository into a cache on the state volume, and installs charts with the
**bundled `helm` binary** (Helm SDK pinned in the same image).

## Repository contract

```
<repo-root>/
  apps/
    jellyfin/
      Chart.yaml              # the folder IS the chart
      values.yaml
      templates/...
      naslos-app.yaml         # install-config (metadata + schema + defaults + services + exposure)
```

Channels map to git branches on the Naslos side: a source's channel map
(`apps.officialSource.channels`, or the `channels` field when adding a source)
maps a channel name to a branch in the repository. A repository with only a
`main` branch uses `{Prod: main}`. A channel pointing at a missing branch
reports an error for that source.

### `naslos-app.yaml`

```yaml
name: jellyfin                 # required, must equal the folder name (DNS-1123)
displayName: Jellyfin
description: Free media system
category: media
icon: "📺"                    # short text fallback shown when the chart has no icon
website: https://jellyfin.org
version: 10.9.0                # informational; Chart.yaml's version wins
tags: [media, streaming]
schema:                        # JSON Schema (object) driving the config form;
  type: object                 # its property tree is the install/update whitelist
  properties:
    timezone: { type: string, title: Timezone, default: UTC }
  required: []
defaultValues:
  timezone: UTC
services:                      # what the subdomain routes to
  - name: "{{ .Release.Name }}"   # only the release name may be templated
    port: 8096
    scheme: http
exposure:                      # defaults shown in the install UI
  subdomain: jellyfin
  tls: true
  auth: true
  localOnly: false
  internet: true               # on by default; false = DNS + same-namespace (+ explicit peers) only
  peers: []                    # optional explicit peer app release names allowed to be called
# Optional. Install into the privileged apps namespace (PSA privileged) instead
# of naslos-apps (baseline). Required for a VPN sidecar that needs NET_ADMIN
# (e.g. gluetun in the Prowlarr/qBittorrent charts).
privileged: false
# Optional chart capabilities. `env` = the chart mounts the platform env Secret
# into its main container(s); see "Environment variables".
capabilities: [env]
```

The API also reads the chart's `Chart.yaml` metadata: its `version` overrides
the manifest `version`, and its standard Helm `icon` URL is exposed as
`iconUrl` on `/api/catalog` and `/api/catalog/<name>`. The catalog grid and the
install dialog render that image when it is an absolute `https` URL and fall
back to the manifest `icon` text (`📦` if neither is set). The chart's
`security-headers` middleware allows `https:` in `img-src` for these images;
all other content sources stay locked to the appliance origin.

**Catalog views.** The Catalog tab offers grid, list, and compact layouts; the
choice is remembered in local storage (`naslos:catalog-view`), and every layout
keeps the install action keyboard-operable.

## Repositories (sources)

Each source is `{name, url, auth, credentialsSecret, channels, commit, official}`.
`commit`, when set, must be a full 40-character SHA: the clone is checked out at
exactly that commit and the sync fails if `HEAD` differs (SEC-2026-D6). When it
is empty the source follows its channel branch, so a catalog refresh picks up
new charts without a release. The VM and installer profiles leave the official
`NaslosCharts` source unpinned so merged catalog changes appear on the next
refresh; set `apps.officialSource.commit` when a reproducible/audited catalog is
required. Signature verification is still a follow-up.

| `auth` | Credential |
| --- | --- |
| `public` | none |
| `token` | HTTPS token in a Secret (`token` key) |
| `ssh` | deploy key in a Secret (`ssh-private-key` key) |

Allowed URL forms are `https://`, `ssh://` and `git@host:path`. `git://` is
refused: it is unauthenticated and unencrypted, so an on-path attacker could
serve an arbitrary chart to an install that runs with cluster identity. Other
transports (`file://`, `ext::`) are refused as well. Credentials must never be
embedded in the URL (an HTTPS `user:pass@` is rejected, as is an SSH password):
they belong in the credential Secret. A git error is sanitized before it is
stored/returned, so a URL credential cannot leak through `lastError`.

- The **official** source is seeded from `apps.officialSource` in the chart
  (`SOURCES_OFFICIAL_URL`); its name (by default `naslos`, and always the
  literal `official`) is reserved: an admin source cannot overwrite it.
- Admin-added sources are created via `POST /api/sources`. A source's channel
  map defaults to `Prod`/`Develop`/`Experimental` → same-named branches.
- On a name collision, a **user source overrides the official source** for new
  installs. An installed app is different: its record pins the source, channel
  and chart version it was confirmed with, and upgrades resolve that exact
  entry. Moving an app to another source requires an explicit source in the
  upgrade request; it never happens because a different source now wins the
  name.
- Clones live in `CHARTS_CACHE_DIR` (`/var/lib/naslos/charts`) with one working
  tree per `(source, channel)`; freshness is tracked per **exact channel**, so a
  refresh of one channel does not make another look fresh. An install copies
  the resolved chart to a private per-job directory while holding a per-source
  read lock, so a concurrent refresh cannot change the tree Helm is reading.
  A refresh uses `CHARTS_TTL` (default `15m`); when the remote is unreachable
  the stale clone is served and `lastError` is recorded. The API also refreshes every source in the background at that TTL
  (rebuilding the catalog snapshot each cycle), so new chart versions surface
  without pressing Refresh; a failed cycle keeps the previous snapshot.
  `POST /api/sources/refresh` forces a refresh now (the Installed tab's
  **Check now** button).
- The clone guard rejects path traversal and refuses repositories beyond the
  size/file-count limits.
- **Charts may not contain links.** Git checks out with `core.symlinks=false`
  (a link becomes a plain file holding the target path), and before every
  install/upgrade the API walks the chart and refuses any symlink, hard link,
  device, fifo, file over 5 MiB, or tree over 5000 entries. This matters because
  the Helm loader reads chart files; a symlinked file would have let a chart
  render `/var/lib/naslos/buddy-identity.json` into a manifest.

## Secret redaction

Values the catalog marks as secret (`format: password` or `writeOnly: true`)
are masked in API responses at every nesting depth by their JSON-pointer path
(for example `/postgresql/auth/password` and `/smtp/credentials/token`), and the
pointer list is persisted on the installed-app record as `secretPaths` and
returned as `redactedKeys`. The
config form receives the same list and an untouched field is sent back as
`null`, which the API treats as "keep the stored value" on upgrade. Redaction
uses the **union** of the persisted pointers and the pointers the current
catalog schema declares: a catalog entry that declares no secret (or has no
schema at all) cannot un-mask a value the record knows is secret, and a schema
that adds a pointer masks it immediately. A redacted field whose value came
from the chart or catalog defaults (so it is not in the stored override diff)
is restored from those defaults on reconfigure instead of being overwritten
with the `null` the form echoed back. If the catalog entry is missing and
the record has no persisted pointer list, the API omits the value map entirely
and sets `valuesOmitted: true` rather than guess.

## Environment variables

A manifest that declares `capabilities: [env]` (every chart in the official
repository does) lets an operator add custom environment variables per installed
app. The platform stores them in a Secret named `naslos-env-<release>` in the
app's namespace and never writes them into the app record or Helm values. The
chart mounts it on its main container(s) only:

```yaml
envFrom:
  - secretRef: { name: naslos-env-{{ .Release.Name }}, optional: true }
```

and rolls on the platform-owned annotation:

```yaml
metadata:
  annotations:
    naslos.io/env-checksum: {{ .Values.naslosEnvChecksum | default "" | quote }}
```

Install and reconfigure validate names (`^[A-Za-z_][A-Za-z0-9_.-]*$`, ≤128
bytes, unique, no `NASLOS_` prefix) and size (≤100 variables, ≤32 KiB per value,
<512 KiB total). Chart-set names on the containers that mount the Secret are
reserved and fail the job with `env var X is set by the chart`. The Secret is
written before Helm and removed if the install fails or the app is uninstalled;
an upgrade snapshots it and restores the previous data when Helm fails. A chart
that drops the capability keeps the Secret and records a warning instead of
failing the upgrade. `GET /api/apps/{name}` returns
`env: [{name, value, secret}]` (secret values are `null`); `GET /api/apps` does
not read the Secret.

## App DNS records

When a base domain sets `appRecordsDdnsEntry` (see
[dynamic-dns.md](dynamic-dns.md#app-records-fr-dns-09)), every **Public** app on
that domain gets a CNAME `<subdomain>.<baseDomain>` pointing at the DDNS entry's
hostname. The toggle is per domain and only offered for `ovh` and `cloudflare`
domains. The record is created after install, follows exposure/level changes,
subdomain/domain changes (delete + create), and uninstall (delete); a name held
by a different record is left untouched and surfaced as a DNS error on the app
(`GET /api/apps/{name}` → `dns`). Local apps get no public record. A **Private**
app (`exposure.level: "private"`, FR-NB-13/14) gets only an A record
`<subdomain>.<selected-managed-domain>` → the connected NetBird IPv4 while
remote access is enabled and connected, through the same OVH/Cloudflare
ownership/adoption rules, and never a public CNAME; disconnecting removes the
owned A record and LAN access stays on the local host. `POST
/api/apps/{name}/dns/reconcile` retries manually; failed records also retry on
the catalog-refresh cadence. A chart install or exposure change never fails
because DNS failed.

## Install / manage lifecycle

Apps install into the `naslos-apps` namespace (PSA `baseline`), separate from
the platform (`naslos`) and the privileged workloads (`naslos-privileged`). An
app that declares `privileged: true` installs into `naslos-apps-priv` (PSA
`privileged`) instead, so only VPN-style apps get the relaxed profile.

| Action | API | Behavior |
| --- | --- | --- |
| List catalog | `GET /api/catalog` | Source/channel-tagged summaries |
| Catalog detail | `GET /api/catalog/{name}` | Full entry incl. `schema`, `services`, `exposure`, `capabilities` |
| Install | `POST /api/apps {name, values, exposure, baseDomain, confirmed, privilegedConfirmed?, datasets?, env?}` | `confirmed` MUST be `true`; a catalog entry with `privileged: true` also requires `privilegedConfirmed: true`, and the UI shows a second, red confirmation (SEC-2026-D8). Defaults are merged, client keys outside the catalog schema are stripped, and the result is validated against the schema inside the install job; a violation fails the job (the request is still `202`) (SEC-2026-D7). Only the operator's override diff (plus platform-derived values such as the pool StorageClass) is stored on the record — the chart defaults are not persisted, so a later chart bump applies its new defaults. A host (the local `subdomain` + effective `baseDomain` and, for a Private app, `<subdomain>.<selected-managed-domain>`, including the catalog default) already claimed by another installed app makes the job fail naming the owner (S-8). `env` is rejected with a 400 when the chart lacks the `env` capability. `datasets` selects any number of registered datasets; with `apps.isolation.enabled` the app gets its own namespace, a PV/PVC per dataset (baseline) or host paths (privileged), and the chart receives the platform-owned `datasets` value (one `{name, mountPath: "/datasets/<name>", claim|hostPath}` entry each, plus the legacy `datasetsClaim`/`datasetsClaims` or first `hostPath`). Chart loaded from the clone. Enqueues an install job → `202 {jobId, state}` |
| List installed | `GET /api/apps` | Records + live status, orphan flag, URL |
| Detail | `GET /api/apps/{name}` | Record + status |
| Reconfigure | `PUT /api/apps/{name} {values, datasets?, env?}` | Enqueues a `helm upgrade` job with the full value set → `202 {jobId, state}`. An omitted `env` keeps the variables, `[]` removes them; a submitted list replaces them (a `secret` with `value:null` keeps the stored value). `datasets` omitted keeps the selection, `[]` detaches all (an isolated app must keep at least one), a list reconciles adds/removes; removed claims are deleted after Helm succeeds. The submitted `resources` object replaces the stored one (an omitted key is a cleared field, `{}` clears all limits; explicit nulls are pruned). The upgrade re-reads the chart and merges its **new** defaults underneath the stored override diff, so changed defaults (including `image.tag`) reach the release; the platform-owned pool StorageClass under `persistence` is re-applied after the merge. The merged values are validated against the catalog schema and their `resources` CPU/memory quantities and namespace quota before Helm. A dataset change on a record outside a per-app isolation namespace fails the job with a reinstall message |
| Exposure | `GET`/`PUT /api/apps/{name}/exposure` | Orthogonal toggles + `baseDomain`, re-renders the route (synchronous) |
| Route targets | `GET /api/apps/{name}/services` | Services the release rendered (discovery fallback / UI picker) |
| Logs | `GET /api/apps/{name}/pods` + `GET /api/ws/logs` | Pods/containers of the app for the drawer's live log pane (read-only; tail 200 + follow). The API's `pods/log` grant is `get`-only in the app namespace |
| Uninstall | `DELETE /api/apps/{name}` | Enqueues an uninstall job (`helm uninstall` + route delete + record delete) → `202 {jobId, state}` |
| Job list | `GET /api/apps/jobs` | Running plus the last ~20 finished lifecycle jobs |
| Job detail | `GET /api/apps/jobs/{id}` | `state` (`running`/`succeeded`/`failed`), `stage` (`preparing`/`installing`/`finalizing`), `message`, `error` |
| Update summary | `GET /api/apps/updates` | `{count, apps:[{name, installedVersion, latestVersion, imageUpdate}]}` from `record.chartVersion` + the catalog, plus the cached image-drift snapshot (no Helm or registry calls) |
| Slots | `GET`/`PUT /api/apps/namespaces` | `{baseline:{provisioned,limit,used,available}, privileged:{...}}`; `PUT {limit}` raises or lowers the usable baseline slots up to the chart-provisioned pool (never below the installed count). The Installed tab shows usage and edits the limit |
| Usage | `GET /api/apps/usage` | Live per-app CPU/RAM/network from the kubelet summary proxy (see [monitoring.md](monitoring.md)); always `200`, `available:false` when unreadable |

Install/upgrade/uninstall run as **background jobs** (FR-APP-18): a cold
install's Helm `--wait` can take minutes, so the handler validates, enqueues and
answers `202` while the job runs under a server-owned context — a closed modal
or a navigated-away page no longer cancels it. The UI keeps a global job drawer
and a completion toast. A second job for an app already running one is `409`.
Jobs are in-memory: an API restart abandons a running job (records/routes
re-converge on boot via `reconcileApps`), and a partial Helm release may need a
manual retry.

If a manifest declares no `services[]`, the API discovers the release's
Services after install (matched by the Helm release annotation/label) and routes
to the first; `/api/apps/{name}/services` lists the candidates for the exposure
UI's picker.

Installed-app records are persisted in `APPS_CONFIG` (`/var/lib/naslos/apps.json`).
A Helm release found in the platform namespace without a catalog match is
**backfilled as orphaned** (shown, but not reconfigurable).

### Installed tab and updates

The Apps page opens on the Installed tab, paints the last in-session list
immediately while revalidating it, and `GET /api/apps` resolves release status
concurrently so the tab is not gated by a serial Helm loop.

The Installed tab is one compact row per app: icon, display name, the API's
release status (`running`, `failed`, `pending`, `stopped`, `superseded`, `missing`), the
installed version, live CPU/RAM/network and any last error. Rows with a newer
chart show an amber `→ v<latest>` button; rows whose floating image tag now
resolves to a different registry digest show `new image` (the detail drawer
prints the running and served short digests). Both use the same update action:
it confirms the change, then calls `PUT /api/apps/{name}` with `{}` (stored
values and datasets are preserved) and tracks the resulting upgrade job. Because
upgrade resolves the catalog winner, the confirmation also warns when the
app's recorded source/channel differs from the catalog entry that would be used.

**Image releases (FR-APP-27).** Charts ship floating tags (`latest`, `stable`,
`release`) with `imagePullPolicy: IfNotPresent`, so a Helm upgrade with unchanged
values would not fetch a newly released image. A background pass on the same
`CHARTS_TTL` cycle resolves each installed app's container image tags against
its registry (anonymous Docker Registry v2). A multi-arch tag is matched
against either the top-level index digest or its `linux/amd64` manifest,
because runtimes report one or the other; the resolved digest is compared with
the digest the running pod pulled. Drift is cached per app and surfaced as
`imageUpdateAvailable` / `imageCurrent` / `imageLatest`; digest lookups cache for
`IMAGE_CHECK_TTL` (chart `apps.imageCheckTTL`, default 1h), and `/api/apps` +
`/api/apps/updates` make no registry calls. Digest-pinned images,
unreadable/private registries and a catalog chart older than the installed one
never report an image update. After a successful upgrade with a known drift the
API strategically patches only the drifted containers to
`imagePullPolicy: Always` with a `naslos.io/image-refresh` pod annotation, waits
for the bounded rollout, and rolls the pods; a failed pull or rollout is
recorded as the app's `lastError` and the drift is retried on the next cycle.
That patch is written by a different field manager than Helm's server-side
apply, so app installs and upgrades pass `--force-conflicts`: Helm remains the
owner of the release objects and the refresh cannot wedge later upgrades (or
their automatic rollback) on `imagePullPolicy`. Upgrades use Helm v4's
`--rollback-on-failure` rather than the deprecated `--atomic`, which only emits
a warning.
The chart's `networkPolicy.imageEgress` (default on, port 443, API pod only) is
the egress allow for a policy CNI.

The header reports the app/update counts, aggregate live usage, an **Update all
(N)** action when at least one listed app has an update, and a **Check now**
button (`POST /api/sources/refresh`). Update all opens a confirmation listing
each `installed → latest` pair (repeating the source-switch warning where it
applies), snapshots the target list, then enqueues one `PUT /api/apps/{name}`
with `{}` per app and tracks every job in the shared drawer; apps already
running a job are omitted, and enqueue failures are reported in the header.
`/api/apps/updates` feeds the Installed tab badge and the Apps sidebar dot (no
Helm calls, so it can lag the per-row live value briefly); `/api/apps/usage` is
polled every 5s only while the tab is visible and drives the row values plus the
drawer's 5-minute sparklines
(client-side history only). The right-side detail drawer shows version/source,
usage tiles, editable CPU/memory requests and limits (the chart's `resources`
value, flat or per component), live logs, URL, chart, timestamps, datasets,
exposure summary and the Open/Configure/Exposure/Uninstall actions; opening
Configure or Exposure closes the drawer first so overlays never stack. Saving
resources writes `{values:{resources}}` through `PUT /api/apps/{name}`, so the
change runs the normal upgrade job (the app restarts). The drawer shows the
per-app namespace quota (`GET /api/apps/{name}/quota`) and an invalid quantity
or a total above that quota is rejected before Helm.

## Exposure → routing

The API owns one `IngressRoute` per app plus the middlewares it references in
the platform apps namespace (where the domain TLS `Secret` was issued), and one
Internet-egress `NetworkPolicy` per app in the app's namespace, and converges
them on startup. The route targets the app `Service` in its own namespace through
Traefik's `allowCrossNamespace`; the wildcard private key is never copied into
an app namespace. Every app route ends with the `naslos-app-strip-authelia-cookie`
middleware, a chart-shipped Traefik local plugin that deletes `authelia_session`
after `forwardAuth` has validated it, so an app backend never receives the
parent-domain SSO cookie.

| Setting | Effect |
| --- | --- |
| `baseDomain` | the domain the route hangs off; selectable among the configured domains (primary first), default the primary |
| `subdomain` | `Host(<subdomain>.<baseDomain>)`; empty ⇒ no route (cluster-internal only) |
| `tls` | on ⇒ `websecure` + TLS Secret; off ⇒ `web` (plain HTTP), no redirect |
| `auth` | on ⇒ Authelia forwardAuth middleware; only offered when the selected `baseDomain` is in the effective SSO list |
| `level` | D9 exposure level `local` (LAN only), `private` (LAN + NetBird), `public` (Internet); legacy records without it migrate from `localOnly` (true → local, false → public); Private requires TLS and auth+TLS both off stays local |
| `localOnly` | legacy flag kept derived from `level`: true for Local, false for Private/Public; on ⇒ `IPAllowList.sourceRange` rendered from the comma-separated `EXPOSURE_LOCAL_ONLY_CIDR` list |
| Private routing | keeps `Host(<subdomain>.<baseDomain>)` for LAN and adds `Host(<subdomain>.<selected-managed-domain>)` (or one combined route when equal) with `IPAllowList.sourceRange` = `[LAN CIDRs, NetBird CIDRs]` (`REMOTE_ACCESS_NETBIRD_CIDRS`, default `100.64.0.0/10`); distinct hosts get separate IngressRoutes with their own domain wildcard TLS Secret and per-domain Authelia URL, the managed domain must be SSO for authenticated Private (FR-NB-15); never an un-allowlisted route |
| `internet` | on (default) ⇒ additive `<app>-internet` `NetworkPolicy` allowing public egress (never the cluster, LAN, NetBird CGNAT `100.64.0.0/10`, or metadata ranges); off ⇒ only the base DNS + same-namespace policy |
| `peers` | explicit list of other installed app release names this app may call across per-app isolation namespaces; cross-app traffic is denied by default and opened only via API-managed `<app>-peers` (egress) and `<app>-peer-ingress` (ingress) policies |

The opt-out is enforced only for a baseline app with a dedicated namespace
(`apps.isolation.enabled`, the install default). Privileged namespaces (their
base policy always allows Internet) and the legacy shared `naslos-apps`
namespace (a namespace-wide policy cannot target one app) reject
`internet: false` with a 400 instead of silently leaving egress open.

The API's `security-headers` middleware deliberately omits
`stsIncludeSubdomains`, so a TLS-off app subdomain is not HSTS-forced by the
main UI. Auth uses an Authelia forwardAuth middleware created in `naslos-apps`
that points at the Authelia Service FQDN (no cross-namespace Traefik reference).

## Domains & certificates

| Action | API |
| --- | --- |
| List / add domain | `GET`/`POST /api/domains` |
| Read / update / delete | `GET`/`PUT`/`DELETE /api/domains/{domain}` |
| Certificate status | `GET /api/domains/{domain}/certificate` |
| Promote / demote SSO | `POST /api/domains/{domain}/sso {enabled}` |
| Providers | `GET /api/providers` |

A domain record is
`{baseDomain, dnsProvider, credentialsSecret, providerConfig, acmeEmail,
environment, primary, sso}`. For each non-primary domain the API renders an ACME
DNS-01 `Issuer` and a wildcard `Certificate`
(`dnsNames: [<domain>, "*.<domain>"]`) into `naslos-apps`. The **provider** and
its solver come from the declarative registry
([dynamic-dns.md](dynamic-dns.md)): built-in `cloudflare` (`api-token` key),
`rfc2136` (`tsig-secret` key), `ovh` (the OVH cert-manager webhook solver —
endpoint in `providerConfig`, application key/secret and consumer key in the
Secret) and `passthrough` (a raw cert-manager solver on the record). The Domains
form lists
the registry's certificate-capable providers and renders each provider's fields;
secret fields are written to a Secret in `naslos-apps` and never returned. The
SSL page is gated on the cert-manager CRDs; `make crds` installs them.

### SSO promotion

The effective SSO list is the primary domain plus any registered domain whose
`sso` flag is set, unioned with the chart's `sso.domains` (`SSO_DOMAINS`) as a
floor. The chart entry cannot be demoted from the UI (edit values), but a
store-flagged domain can: `POST /api/domains/{domain}/sso {enabled}` sets the
flag and takes effect live. The API renders the session cookies and the
`access_control` rules into the `naslos-authelia-sso` ConfigMap (mounted at
`/config-sso`, injected by Authelia's `fileContent` template filter) and restarts
Authelia, which reads its configuration only at startup. The restart is a delete
of the deterministic `naslos-authelia-0` pod (the StatefulSet recreates it), so
the API's RBAC never includes workload write. Because Authelia's session cookie
is scoped per domain, a promoted domain also needs its own portal: the API
renders an IngressRoute per non-primary SSO domain in `naslos-apps` (where it
already has Service/IngressRoute rights) targeting an ExternalName Service that
aliases the Authelia Service in the release namespace, with the domain's wildcard
TLS Secret. Traefik needs `providers.kubernetesCRD.allowExternalNameServices`
(the chart sets it). The ConfigMap is
`helm.sh/resource-policy: keep` and the API reconciles it on startup, so a
promotion survives an API restart and a `helm upgrade`. Promoting the primary is
rejected (400 — it is always SSO), and demotion is refused (409, naming the apps)
while any installed app has `auth` on that domain.

## Schema-driven forms

`GET /api/catalog/{name}` returns `schema` (JSON Schema); the UI renders
`SchemaForm` from it:

| Schema feature | UI control |
| --- | --- |
| `type: string` | input |
| `format: password` / `email` | password / email input |
| `type: boolean` | toggle |
| `type: integer` / `type: number` | numeric input, submitted as a number (the API also coerces numeric strings) |
| `pgid` (`integer`) | group select with `naslos_users (10000)` and `default (1000)` |
| `type: object` (nested) | nested section |
| `required`, `default` | marked / prefilled |

The schema is also the **whitelist of client-settable Helm values** (S-1). At
catalog load every object node that declares `properties` is hardened with
`additionalProperties: false`, so a catalog cannot accidentally accept
arbitrary keys. On install and reconfigure, any submitted key that is not in
the schema's property tree is dropped (the job log lists the stripped paths)
and the rest is validated against the schema. Four classes of chart value are
never accepted from a client, even when a schema lists them: `image`,
`privileged`, `hostPath`, `serviceAccount`, plus every key whose name
identifies a container/pod-spec control — `command`, `args`, `extraContainers`,
`sidecars`, `tolerations`, `nodeSelector`, `priorityClassName`, pod affinity
(`podAffinity`, `nodeAffinity`, `podAntiAffinity`), `hostAliases`, `hostPort`,
`runtimeClassName`, `capabilities`, `allowPrivilegeEscalation`,
`seccompProfile`, `lifecycle`, `dnsPolicy`, `dnsConfig`,
`topologySpreadConstraints`, `hostUsers`, `sysctls`, `podSecurityContext`,
`securityContext`, `imagePullPolicy`, `hostNetwork`, `hostPID`, `hostIPC`,
`volumes`, `volumeMounts`, `containers`, `initContainers`,
`serviceAccountName`, `automountServiceAccountToken` and similarly named
variants (matched case-insensitively by name fragment and by a
`…Command`/`…Args` suffix). Charts may still set those through their own
`values.yaml` or the manifest `defaultValues`; only operator-supplied values
are filtered. A map-typed `additionalProperties` schema is preserved as the
per-key whitelist for dynamic fields, and a composed schema (`$ref`, `allOf`,
`anyOf`, `oneOf`) is resolved when whitelisting and validating; composed nodes
are not force-hardened with `additionalProperties: false`, which would reject
sibling properties. `allOf`/`$ref` union their property maps (a key declared by
any branch is kept; only a key no branch declares is stripped), an `anyOf`/
`oneOf` key is allowed when any branch allows it, and an empty or
`required`-only branch never disables the whitelist. Values outside
the schema that come from the chart/catalog defaults are still sent to Helm —
they are simply not validated by the catalog schema. The drawer's `resources`
editor is the one client value accepted outside the schema (no catalog declares
it): it still goes through the CPU/memory quantity and namespace-quota checks.

Naslos datasets are owned by `admin:naslos_users` (10001:10000). An app that
mounts a dataset must run with group `10000`; the install form sets PUID/PGID
to `10001`/`10000` when the first dataset is selected, and the group select can
change it on install or reconfigure.

## Adding an app

1. Create `apps/<name>/` in the chart repository with `Chart.yaml`,
   `values.yaml`, templates and `naslos-app.yaml`.
2. Set `name` equal to the folder, declare `services` and `exposure` defaults.
3. Commit to the appropriate branch (`Prod` for stable) and refresh from the UI
   or `POST /api/sources/refresh`.
4. See [development.md](development.md#extending--add-a-catalog-app) for the
   local checklist.

## Storage for apps

Apps use `local-path-provisioner`, the only provisioner installed; the
`naslos-zfs` ZFS LocalPV storage class was removed (AUDIT-M13) — see
[storage-zfs.md](storage-zfs.md#storage-classes--app-data).

PSA `baseline` (the `naslos-apps` namespace) forbids `hostPath` volumes, but
Naslos datasets are host directories. The API creates one PV/PVC per selected
registry dataset and the chart mounts every attached dataset at
`/datasets/<name>` through the platform-injected `datasets` value. Privileged
apps (`naslos-apps-priv`) receive the dataset host paths instead and mount them
directly. With no dataset attached, charts keep their legacy single-volume
fallback: the static RWX `naslos-datasets` PV/PVC (`apps.datasets`) for baseline
charts, or `hostPath` for privileged charts.

## Operational notes

- **The cluster must be able to reach the git host.** A clone runs from the API
  pod, so enable `networkPolicy.gitEgress: true` (on in `values-vm.yaml`) to
  allow outbound git (HTTPS 443 / SSH 22); narrow
  `networkPolicy.gitEgressCIDRs` (default `0.0.0.0/0`) for a restricted network.
  A failed clone is surfaced as the source's `lastError`.
- **Wildcard DNS is a prerequisite** for app subdomains: point `*.<domain>` at
  the node (router/dnsmasq/registrar). Without it, app hostnames do not resolve.
- **TLS apps reference a certificate Secret in `naslos-apps`.** The route lives
  in that namespace and references the base domain's wildcard Certificate
  `secretName` (from its domain record); `APPS_TLS_SECRET` is only the fallback
  name when no domain record exists. Nothing is copied into the app namespace:
  when no Secret exists the route still requests TLS and Traefik serves its
  default certificate. A `.local` domain can never get a public cert — keep TLS
  off or expect the self-signed warning for `.local`.
- **Third-party charts are privileged, but cannot own routing.** Helm runs as
  the reduced `naslos-helm` ServiceAccount (SEC-2026-D1/D4): it can create
  workloads, Services, ConfigMaps, Secrets and PVCs but **not** Traefik
  `IngressRoute`/`Middleware`, `Ingress`, `NetworkPolicy`, cert-manager objects,
  RBAC or cluster-scoped resources. Native Kubernetes Ingress is disabled and a
  fail-closed admission policy rejects any Helm `Ingress`/`NetworkPolicy` write.
  The API creates and reconciles the app route and policy itself. A chart that
  ships its own `IngressRoute` or `Ingress` now fails instead of silently
  becoming same-origin with the UI or racing the platform isolation policy.
- Charts can create their own Secrets/PVCs; the platform mounts the datasets
  the operator attached to the app at `/datasets/<name>`. The threat model and
  migration notes are in [datasets-isolation.md](datasets-isolation.md).
- SSH chart sources require a pinned `known_hosts` (SEC-2026-B1).

## Install integrity

- **Namespace isolation is reserved, not raced.** The record used to be written
  only after Helm finished, so two concurrent installs of different apps both
  picked the same free `naslos-app-N`. Each install now reserves a namespace
  under the manager lock (records ∪ reservations) and releases it on success or
  failure; the record takes over once written.
- **Privileged consent is re-checked at run time.** `POST /api/apps` validates
  `privilegedConfirmed` against the catalog snapshot the operator saw, but the
  job re-resolves the (refreshable) catalog. `Manager::install` refuses a
  privileged app whose request did not carry the confirmation, so a catalog
  refresh between confirm and execution cannot silently escalate.
- **Upgrade validates values.** `PUT /api/apps/{name}` runs the same
  schema-whitelist validation as install before calling Helm, plus the
  `resources` CPU/memory quantity check used by the drawer's resource editor.
- **Client values are schema-whitelisted.** Install and reconfigure strip keys
  outside the catalog schema's property tree and every platform-sensitive key
  (`image`, `privileged`, `hostPath`, `serviceAccount`, …), so a values blob
  cannot replace the app image or mount an arbitrary host path (S-1).
- **Chart defaults flow through upgrades.** The record stores only the
  operator's override diff; upgrade re-reads the target chart and merges its
  current defaults underneath, so a chart bump's changed `image.tag` and other
  defaults are applied (S-2).
- **A host has one owner.** Install and exposure updates reject a
  `subdomain.<baseDomain>` that another installed app already claims, naming
  the owning app (S-8). The comparison and the record write happen under one
  store lock, so two concurrent installs (or an install racing an exposure
  update) cannot both claim the same host.
- **Secret values are not returned.** Catalog fields marked
  `format: password` (or `writeOnly: true`) are masked as `null` in
  `GET /api/apps` and `GET /api/apps/{name}`, with the names listed in
  `redactedKeys`. Echoing `null` back on upgrade keeps the stored value. The
  values are still stored in `apps.json`; moving them to a Kubernetes Secret is
  tracked as D7.

## Exposure safety in the UI

The install wizard reflects the backend rules instead of silently installing an
unsafe exposure. A catalog entry with `exposure.auth: false` or
`exposure.tls: false` shows a red warning in review and requires a second,
explicit checkbox before Install enables; an entry with both off is preselected
as cluster-internal (`localOnly`). The installed-app **Exposure** editor applies
the same rule: turning auth or TLS off requires the acknowledgement, and
changing to a non-SSO base domain warns that Authelia login was turned off
instead of clearing it silently. Password fields are masked in the review
step. Dismissing a running app job is disabled (it only hid the "already
running" conflict), and a job evicted from the server's list stops polling.
