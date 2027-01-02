# Installer contract

Stable interfaces between **Naslos-Linux** and the desktop installer
(**Naslos-Installer**, a separate repository). Anything here is a contract: a
change to a name, path, payload, exec command or pack field must update this doc
**and** the installer in the same release (AGENTS "Docs rule"; spec
`FR-INSTALL`).

The installer does not import Naslos-Linux code. The only coupling is the
versioned **install pack** plus the interfaces below.

## 1. Install pack

Built by `make install-pack` (`scripts/build-install-pack.sh`), published by the
`release` GitHub Actions workflow on a semantic **`vX.Y.Z`** tag, and
embedded by the installer: `scripts/fetch-install-pack.sh` resolves the **newest
`vX.Y.Z` tag** of this repo, downloads the tarball, verifies its sha256 (and the
loader then verifies every member checksum), and extracts it into a gitignored
`installpack/` that is `go:embed`-ed. The Makefile derives the installer's
`ExpectedTalosVersion`/`ExpectedSchematicID` gate from that pack's
`metadata.json`. Non-semver tags (e.g. a moving `latest`) are ignored.

A released pack pins every chart image by digest from the **public** registry
`ghcr.io/aessemops/naslos-*` (FR-INSTALL-13): the `vX.Y.Z` workflow publishes the
images first, then rewrites the packed `values-installer.yaml` so each renders
`repository@sha256:…` (a digest wins over a tag). The in-tree
`values-installer.yaml` keeps tag placeholders, so a local `make install-pack`
(or `audit.sh`) is tag-only; only a released pack is digest-pinned. The nine
chart images are `api`, `agent`, `ui`, `samba`, `nfs`, `terminal`, `openldap`,
`vmd` and `files`; the pack build fails closed unless every one is present in
the digest map (the release guard separately requires every chart tag to match
`appVersion`). The provisioned node has no `imagePullSecret`, so the packages
must be **public**.

After attaching the pack, the `release` workflow sends a
`repository_dispatch` (`naslos-release`) to `AessemOps/Naslos-Installer`, so
publishing a pack rebuilds and republishes the installer against it (requires
the `INSTALLER_DISPATCH_TOKEN` secret in this repo). The installer release
version MUST equal the Naslos version (`vX.Y.Z` ↔ `naslos-vX.Y.Z`, app and
engine `X.Y.Z`); never publish an installer-only patch.

`naslos-install-pack-<version>.tar.gz`:

```
naslos-install-pack-<version>/
  metadata.json
  charts/naslos/                       umbrella chart + charts/*.tgz subcharts
  charts/naslos/values-installer.yaml
  charts/cert-manager-webhook-ovh-<ver>.tgz   OVH DNS-01 solver (standalone chart)
  machine-config/naslos-installer.yaml.tmpl
  machine-config/vm-lan-bridge.yaml   optional VM LAN bridge patch (opt-in only)
  cilium/cilium.yaml
  manifests/local-path-v0.0.26.yaml
  manifests/cert-manager-crds.yaml     cert-manager CRDs (apply before it)
  schematic/naslos.yaml
```

`metadata.json`:

| Field | Meaning |
| --- | --- |
| `name` | `naslos-install-pack` |
| `formatVersion` | currently `1`; a change is a breaking pack change |
| `naslosVersion` | product/app version (`Chart.yaml` `appVersion`) |
| `chartVersion` | umbrella chart version |
| `chartAppVersion` | umbrella chart `appVersion` |
| `talosVersion` | Talos version the pack targets (e.g. `v1.15.0`) |
| `schematicId` | Image Factory schematic id for the ZFS + NetBird installer/ISO |
| `kubernetesVersion` | (additive) the Kubernetes version the installer generates and the web upgrader targets (e.g. `v1.37.0`) |
| `isoUrls` | `{"metal-amd64": "https://factory.talos.dev/image/<schematicId>/<talosVersion>/metal-amd64.iso"}` |
| `generatedAt` | UTC build timestamp |
| `checksums` | map of every other member path → sha256 |
| `images` | (additive; released packs) map of chart component → `ghcr.io/aessemops/naslos-<component>@sha256:…` for `api`, `agent`, `ui`, `samba`, `nfs`, `terminal`, `openldap`, `vmd`, `files`. The installer's parser ignores unknown fields, so its absence (a local pack) is fine |

The packed `values-installer.yaml` also carries a `release` block with the same
version facts plus the Kubernetes pin; the web upgrader reads it (§7).

The installer MUST verify every `checksums` entry before use and MUST refuse a
pack whose `talosVersion`/`schematicId` differ from the values it was built to
expect. `naslosVersion` is recorded in the recovery README.

### 1.1 Machine-config template

`machine-config/naslos-installer.yaml.tmpl` is a Talos machine-config **patch**
(one or more YAML documents) applied on top of the config generated from
`pkg/machinery`. It contains exactly three engine placeholders that MUST be
substituted before parsing:

| Placeholder | Value |
| --- | --- |
| `{{NODE_SUBNET}}` | the node's IPv4 /24, e.g. `192.168.1.0/24` |
| `{{INSTALL_DISK}}` | the install disk chosen by the operator, e.g. `/dev/vda` or `/dev/nvme0n1` |
| `{{INTERFACE}}` | the node's real NIC name, detected from the maintenance-mode Talos link/address resources (e.g. `eth0`, `ens3`, `enp1s0`) |

`{{INSTALL_DISK}}` MUST come from an explicit `--install-disk` argument; the
engine MUST NOT default to a device name. A non-dry-run install MUST also
require `--confirm-wipe=<same device>` so a typo cannot erase the wrong disk.
The value MUST be an absolute path under `/dev/`, contain no whitespace, `..`
or shell metacharacters, and MUST NOT be a partition when the node is known to
expose whole disks (the engine refuses a value that is not a whole device when
it can identify one). Choosing the disk is the operator's decision: the engine
does not infer it from the boot order.

It pins the installer image to
`factory.talos.dev/metal-installer/<schematicId>:<talosVersion>` (the
platform-specific Image Factory path; `/installer/` is legacy/deprecated),
keeps the ZFS kernel module, disables flannel/kube-proxy, fixes host DNS and
inlines Cilium (`cilium/cilium.yaml`). Talos v1.15 `gen config` also emits a
stock `UnattendedInstallConfig`; the engine MUST strip it so the template's
`machine.install` stays authoritative (the Makefile `bootstrap-vm` target does
the same with a Python one-liner) and MUST pass `--kubernetes-version` v1.37.0
explicitly (1.15 defaults to 1.38.0). The template carries an
`EtcdMemberConfig` document for the LAN subnet pins; Talos 1.15 rejects a
legacy `cluster.etcd` block alongside its generated `EtcdCAConfig` +
`EtcdMemberConfig` documents.

#### 1.1.1 Optional VM LAN bridge member (`FR-VMT-04d`)

`machine-config/vm-lan-bridge.yaml` is an **optional** pack member (checksummed
in `metadata.json` like every member). It is **never applied by default and
never silently**: the engine MUST apply it only after an explicit operator
opt-in in the installer wizard. The default install path — the base template
above with its exactly three placeholders, the provisioning bootstrap and the
chart — remains unchanged and creates no bridge. `formatVersion` stays `1`:
the member is additive, so an older engine that ignores unknown members still
installs a pack carrying it.

The member carries **two alternative patch blocks** delimited by the literal
lines `# BEGIN OPTION A` / `# END OPTION A` and `# BEGIN OPTION B` /
`# END OPTION B`. The engine MUST select the block for the operator's chosen
option, discard the other block, substitute the placeholders below, and apply
the selected documents **after** the base template:

| Placeholder | Value |
| --- | --- |
| `{{BRIDGE_NAME}}` | the bridge link to create (1–15 chars, `[a-z][a-z0-9._-]*`; no `/`, no `..`, no leading `-`) — the same name the operator later sets in `virt.lanBridges` |
| `{{BRIDGE_MEMBER}}` | option A: the dedicated second NIC (e.g. `eth1`); option B: the parent uplink NIC (e.g. `eth0`) |
| `{{VLAN_ID}}` | option B: the VLAN id (`1`–`4094`); unused for option A |

- **Option A** — a pure L2 bridge with no `addresses` over a dedicated second
  NIC (`BridgeConfig` with `stp.enabled: false`, no address). The node's
  management uplink is untouched.
- **Option B** — a `VLANConfig` sub-interface (`<member>.<vlanID>`, parent
  `<member>`) plus a `BridgeConfig` over that sub-interface, again with no
  `addresses` and `stp.enabled: false`. The management uplink stays where it
  is.
- **Option C (primary uplink)** is deliberately NOT in the member: it stays a
  day-2 runbook with console access, `--mode=try`/widened timeout, saved config
  and MAC pinning (`docs/vm-lan-bridge.md` §6). The engine MUST NOT apply it
  from the pack and MUST NOT substitute a block that moves the management
  address.
- Applying the member creates only the Talos link documents above. It changes
  no chart value: the operator still enables LAN mode in vmd by setting
  `virt.lanBridges` to the bridge name (for a fresh install the engine MAY offer
  to include that value, but it is an explicit opt-in, not a default).
- A routine Helm or web upgrade MUST never apply or re-render this member. It
  is an install-time, operator-opted node-network change.

### 1.2 Values the engine must set

Apply `-f charts/naslos/values.yaml -f charts/naslos/values-installer.yaml`
plus overrides:

| Value | From |
| --- | --- |
| `domain` | the chosen local domain (`<name>.local`) |
| `sso.domains[0]` | same as `domain` |
| `shares.discovery.name` | the chosen short name (first label of `domain`) |
| `openldap.host` | `ldap.<domain>` (cert SAN + Authelia `server_name`) |
| `networkPolicy.nodeCIDR` | the node's /24 |
| `networkPolicy.ingressPluginsCIDR` | the LAN that reaches the UI |
| `networkPolicy.nfsClientCIDR` | the LAN allowed to mount NFS |
| `<comp>.image.repository` / `.tag` | the published image base for the pack version. **A released pack** already pins `<comp>.image.digest` (or a full `openldap.image` reference): the engine MUST NOT override a digest-pinned reference with a repository/tag, and MUST leave `.image.digest`/`openldap.image` as the pack sets them (FR-INSTALL-13) |

`networkPolicy.publicIngressCIDR` is **not** an engine override: it comes from
the packed `values-installer.yaml` (`0.0.0.0/0`) and adds the public
Traefik-ingress allow for internet-facing nodes. The engine MUST leave it as
the pack sets it; the LAN `ingressPluginsCIDR` still limits non-public entry.
The LAN CIDR override values (`networkPolicy.nodeCIDR`,
`ingressPluginsCIDR`, `nfsClientCIDR`) may be a scalar string or a list of CIDR
strings; the chart renders both forms (FR-NB-10). `networkPolicy.netbirdCIDR`
(default `100.64.0.0/10`) is pack-owned and not an installer override.

**First-run storage and remote access are API-owned, not installer overrides.**
The engine creates no ZFS pool: after the first admin signs in, the `/setup`
wizard plans or imports storage through the guided storage setup API and can
compose folders (FR-EASY/FR-SETUP). NetBird remote access is likewise owned by
the API: `PUT /api/remote-access/netbird` writes the guarded
`ExtensionServiceConfig` from `remoteAccess` node settings, and the one-off
setup key lives only in the `naslos-netbird-setup` Secret in `naslos-keys`
until enrolment purges it (FR-NB-02/05). The install pack ships the
`siderolabs/netbird` extension in its schematic; the engine must not pass any
remote-access key or Secret.

The chart generates `naslos-openldap`/`naslos-openldap-tls` itself (no
out-of-band step). The internal LDAP suffix (`openldap.baseDN`) is fixed at
`dc=naslos,dc=local` and must not follow the public domain: it is baked into the
mdb database on first boot.

## 2. Cluster objects the installer depends on

Namespaces: `naslos` (authenticated services), `naslos-privileged` (agent,
samba, nfs, vmd, **terminal**, naslos-files), `naslos-apps`, `naslos-apps-priv`, and `naslos-keys`
(dataset encryption and key-custody Secrets, FR-ENC-03/FR-NB-02; kept across
uninstall).

| Object | Namespace | Used for |
| --- | --- | --- |
| `deploy/naslos-terminal` | `naslos-privileged` | in-cluster `curl` target for admin creation (has `curl`) |
| `statefulset/naslos-authelia`, pod `naslos-authelia-0` | `naslos` | deterministic exec target for TOTP generation |
| `secret/naslos-proxy` (key `secret`) | `naslos` | `X-Naslos-Proxy-Secret` value |
| `secret/naslos-tls` (`tls.crt`/`tls.key`) | `naslos` | optional OS trust-store import |
| `secret/naslos-netbird-setup` (key `setupKey`) | `naslos-keys` | one-off NetBird enrolment key while connecting; purged once `wt0` appears (FR-NB-02/05); never in the recovery ZIP or config export |
| `secret/naslos-ai-<id>` (key `apiKey`) | `naslos-keys` | write-only model-connection API keys (FR-RAG-02); created/deleted only by the API, never in responses, audit, config export or the recovery ZIP; model runtime/credentials are operator-supplied (cloud provider or local Ollama/OpenAI-compatible server), and per-dataset indexing stays off until an admin configures it and records consent |
| `secret/naslos-openldap` (`admin-password`, `service-password`, `authelia-password`) | `naslos` | chart-generated LDAP credentials; `service-password` is the API write bind, `authelia-password` the read-only Authelia bind (FR-IDN-17) |
| `secret/naslos-openldap-tls` (`ca.crt`, `ldap.crt`, `ldap.key`) | `naslos` | chart-generated LDAP TLS |
| `deploy/naslos-api`, `secret/naslos-talosconfig` | `naslos` | health + node management |
| `deploy/naslos-files` (pod-network Service :9092), `secret/naslos-files` (`token`), `secret/naslos-files-tls` (`ca.crt`/`tls.crt`/`tls.key`), `secret/naslos-files-tls-ca` (`ca.crt`), `secret/naslos-files-ldap` (read-only `authelia-password`/`ca.crt` workload copy) | `naslos-privileged` / `naslos` | file broker (FR-FILE, A1/A2/A3; share links B1; C2 extractor sidecar/index); the token exists in both namespaces, server TLS (including its CA) and the LDAP copy in `naslos-privileged`, CA-only `naslos-files-tls-ca` in `naslos`. The Helm-identity admission guard reserves `naslos-files`, `naslos-files-tls`, `naslos-files-tls-ca` and `naslos-files-ldap` so an installed app chart cannot overwrite them. The `ghcr.io/aessemops/naslos-files` GHCR package MUST be made **public** before a release (operator step, like the other 8 chart images) |

### 2.1 cert-manager and the OVH webhook

The installer provisions the same certificate stack as `make install-vm`;
otherwise a fresh install can only serve the chart's generated self-signed
certificate and the Domains page cannot issue a publicly trusted one.

1. Apply `manifests/cert-manager-crds.yaml` server-side (force-conflicts). The
   CRDs must exist before any `Certificate`/`Issuer` is created.
2. Install `charts/naslos/charts/cert-manager-v1.18.2.tgz` as the release
   `cert-manager` in namespace `cert-manager` with `crds.enabled=false`.
3. Install `charts/cert-manager-webhook-ovh-<ver>.tgz` as the release
   `cert-manager-webhook-ovh` in the same namespace with
   `groupName=ovh.naslos.local` (must equal the API's OVH provider
   `webhook.groupName`), `certManager.namespace=cert-manager` and
   `certManager.serviceAccountName=cert-manager`.
4. Wait for both deployments before installing the Naslos release: the
   `values-installer.yaml` profile sets `ovhWebhook.enabled: true`, whose RBAC
   references the webhook ServiceAccount.

No operator credential is needed at install time. The webhook is
credential-less; OVH API credentials live in per-Domain Secrets written by the
UI. The step needs image-pull egress to `quay.io` (cert-manager) and Docker Hub
(`aureq/cert-manager-webhook-ovh`).

`/var/lib/naslos/buddy-identity.json` is the Buddy Backup **KEK**: losing it
makes every stored backup unreadable, and `helm uninstall` would delete it (the
namespace is `helm.sh/resource-policy: keep`). The recovery README MUST say so.

The recovery ZIP is **not** the system config export (`FR-CFG`, see
[api.md § System config export/import](api.md#system-config-exportimport-fr-cfg-see-specmd-315)).
The ZIP is bootstrap material — `talosconfig`, machine config, the Talos
secrets bundle, `kubeconfig`, the schematic and ISO facts — and is the only way
to rebuild a lost control plane; it contains no application records. The config
export/import is an owner-gated, versioned JSON format for shares, schedules,
domains, DDNS entries, app records and dataset registry entries. It deliberately
contains no PKI, kubeconfig, Secret value or credential. A config export cannot
provision a node, and a recovery ZIP cannot restore application records; back
up both. Import matches records by natural key, ignores exported IDs and never
imports apps or credentials, so it does not replace the installer either. It
also contains no remote-access setup key or peer credentials: the key is
single-use, exists only in the `naslos-netbird-setup` Secret and is purged
after enrolment (FR-NB-05), so a replacement node enrols with a fresh key.

## 3. First admin (`FR-INSTALL-06`)

Reuse the owner-gated API from inside the terminal pod. The exact path is in
[`identity-sso.md`](identity-sso.md#deployment--first-admin):

1. Read the proxy secret:
   `kubectl -n naslos get secret naslos-proxy -o jsonpath='{.data.secret}' | base64 -d`.
2. `remotecommand.Exec` into `deploy/naslos-terminal` (`naslos-privileged`) and
   run `curl` against the API Service with:
   - `Remote-User: <uid>`
   - `Remote-Groups: naslos_admins`
   - `X-Naslos-Proxy-Secret: <secret>`
   - `Content-Type: application/json`
   - body: `{"uid":"<uid>","displayName":"<uid>","email":"<uid>@<domain>","password":"<pw>","groups":["naslos_admins"]}`
3. Verify with `GET /api/users` (same headers) that the uid is present.

Source IP must be in `TRAEFIK_CIDR`; the terminal pod satisfies that. Password
policy: ≥8 chars, upper + lower + number (Authelia `password_policy`).

## 4. TOTP (`FR-INSTALL-07`)

The Authelia image is distroless; the `authelia` binary is on `PATH`, so exec a
binary directly (never a shell, never copy the config/DB out):

```
authelia storage user totp generate <uid> --issuer <domain>
```

Parse the printed `otpauth://totp/...?secret=<BASE32>` URI, render a QR, and
show the base32 secret in large type. Run it in pod `naslos-authelia-0`
(`naslos`). The storage encryption key env lives only in that pod.

**Spike (must be validated live before relying on it):** Authelia 4.38+ changed
second-factor registration; confirm a CLI-generated device lets the portal
accept a code without web enrolment. Fallback: drive portal enrolment and read
the elevated-session one-time code from `/config/notification.txt` when no SMTP
relay is configured. With a relay configured through the API's alert channel the
notifier is `smtp` and the code is emailed instead (FR-IDN-22), so the recovery
path must also handle a mail-delivered code.

## 5. Progress protocol

The engine (`naslos-install`, also embedded as a Tauri sidecar) writes
newline-delimited JSON to stdout; the shell renders the bar/log and cancels by
killing the child. One object per line, e.g.:

```json
{"step":"helm","status":"running","pct":55,"msg":"Installing chart"}
{"step":"totp","status":"running","pct":94,"msg":"Scan this code","data":{"otpauth":"otpauth://totp/...","secret":"BASE32"}}
{"step":"done","status":"ok","pct":100,"msg":"https://naslos.local/authelia","data":{"loginUrl":"https://naslos.local/authelia"}}
{"error":{"step":"bootstrap","msg":"...","output":"..."}}
```

`step` identifiers, `status` and the terminal `done`/`error` shape are the
stable part; `msg` is human text.

The optional `data` object on a step event carries the machine-readable values
the shell must not have to parse out of `msg`:

| Step | `data` keys |
| --- | --- |
| `totp` | `otpauth` (the full `otpauth://` URI), `secret` (base32) |
| `archive` | `path` (the recovery ZIP path) |
| `done` | `loginUrl` (the Authelia portal URL) |

The shell falls back to scanning `msg` when `data` is absent, so an older engine
still drives the wizard.

## 6. ISO

For the pinned schematic (`e9b08940bd0f10cfa3737d241ae24887f63a018a0ec11a13319c0a806b510c21`,
`zfs` + `netbird`) and Talos `v1.15.0` (amd64 only; Image Factory resolves
`zfs 2.4.5-v1.15.0` and `netbird 0.85.0`):

```
https://factory.talos.dev/image/e9b08940bd0f10cfa3737d241ae24887f63a018a0ec11a13319c0a806b510c21/v1.15.0/metal-amd64.iso
```

The installer shows this link (and its checksum) and does not download or write
USB media.


## 7. Web upgrades (`FR-UPD`)

Only a node with `release.profile: installer` is web-upgradable. A plain
`make install-vm` deployment has no `release` block: the API reports versions
and the UI disables Upgrade with a pointer to `make install-vm` (D2). The
production VM profile (`charts/naslos/values-vm.yaml`) sets the facts
explicitly so its web upgrader is wired; keep them in step with the deployed
release.

### 7.1 Release facts

`scripts/build-install-pack.sh` appends this block to the pack's
`values-installer.yaml` (after digest pinning), and adds `kubernetesVersion` to
`metadata.json`:

```yaml
release:
  profile: installer
  naslosVersion: 0.3.0
  chartVersion: 0.3.0
  talosVersion: v1.15.0
  schematicId: e9b0…
  kubernetesVersion: v1.37.0
```

The chart renders them as `NASLOS_RELEASE_{PROFILE,VERSION,CHART_VERSION,TALOS_VERSION,SCHEMATIC_ID,KUBERNETES_VERSION}`.
The in-tree `values-installer.yaml` deliberately has no `release` block, so a
local `helm install` is not upgradable. The installer engine passes the pack's
`kubernetesVersion` explicitly to `generate.NewInput` (never the machinery
default; Talos v1.15 machinery defaults to 1.38.0).

**Cross-repo lockstep (same `X.Y.Z` release):** when this contract's Talos
version, schematic, installer-image path or template changes, `Naslos-Installer`
MUST update its fallback pins and machinery in the same-version release:
`cmd/naslos-install/main.go`, the installer `Makefile`,
`scripts/build-sidecar.sh`, `desktop/ui/src/lib/steps.ts` and its test
fixtures, and `pkg/machinery` to Talos v1.15.0 (explicit
`kubernetesVersion` v1.37.0, `UnattendedInstallConfig` strip, updated
template). The installer MUST reject a version mismatch rather than publish
it. Land the Naslos-Linux pack first, then build the installer at the identical
version.

### 7.2 Source and verification

The API resolves the newest **strict `vX.Y.Z`** GitHub release of
`AessemOps/Naslos-Linux` newer than the running version. `system.updates.source`
is a base URL: a GitHub API releases URL, a mirror serving `releases.json`, or a
path ending in `.json`. A mirror serves a GitHub-shaped array
(`{tag_name, html_url, body, published_at, assets:[{name,
browser_download_url}]}`) with strict `vX.Y.Z` tags and **absolute** asset URLs.
Each release must attach `naslos-install-pack-<X.Y.Z>.tar.gz` and its
`.sha256`; the API verifies the tarball sha256 and then every member checksum
from `metadata.json` before offering it. Nothing is cached unless it verifies.

The **stepping rule** offers the newest release whose `talosVersion` and
`kubernetesVersion` are each at most **one minor** ahead of the running
versions. If the newest is further ahead, the API offers the next eligible
release and reports why. A Naslos upgrade is blocked while the node's Talos or
Kubernetes differs from the *current* release's pins.

### 7.3 Operation Job

The API creates `Job naslos-system-op-<id>` in the release namespace:

| Field | Value |
| --- | --- |
| ServiceAccount | `naslos-upgrader` (ClusterRoleBinding `cluster-admin`) |
| containers | exactly one container; no init or ephemeral containers, no lifecycle hooks, probes or `envFrom` |
| image | `naslos`: the target pack's `images.api` digest. `talos`/`kubernetes`: the running API image (`ghcr.io/aessemops/naslos-api@sha256:…`) |
| command | `["naslos-upgrade"]` (the binary is on `PATH` in the API image) |
| args | `--op <naslos\|talos\|kubernetes> --operation-id <id> --from <running> --version <target> --pack-url <url> --sha256 <approved> --pack-sig-url <url> --pack-pubkey <key> --namespace <ns> --release <release>`; in cached-pack signature mode (`system.updates.packPubkey` set and `api.sharesConfig.enabled`) the 24-argument layout appends `--pack-file /var/lib/naslos/updates/pack-<version>.tar.gz --pack-sig-file <that path>.sig`. Detached `.sig` files are raw 64-byte Ed25519 signatures over the `.tar.gz` bytes encoded as standard base64 (`scripts/sign-install-pack.py`). Without a pubkey the 20-argument layout has empty `--pack-sig-url`/`--pack-pubkey` and no `--pack-*file` |
| env | allowlisted literal names only, no `valueFrom`: `NASLOS_NAMESPACE`, `NASLOS_RELEASE`, `NASLOS_WORKLOAD_NAMESPACE`, `NASLOS_STATE_DIR`, `SYSTEM_UPDATES_SOURCE`, `TALOSCONFIG`, `TALOS_NODES`, `HOME`, `HELM_CACHE_HOME`, `HELM_CONFIG_HOME`, `HELM_DATA_HOME`. `TALOS_NODES` is the comma-separated node list (the mounted talosconfig has endpoints but no node list, and `etcd snapshot`/`upgrade` require `--nodes`); the API refuses the operation with `412` when no Talos client or node list is configured. |
| volumes | `tmp` emptyDir at `/tmp`, `talosconfig` Secret at `/var/run/secrets/talos.dev` (read-only), the state PVC (`naslos-shares-config`) at `/var/lib/naslos` (or an emptyDir when the chart has no state claim), plus the API-server-injected `kube-api-access-*` ServiceAccount projection at `/var/run/secrets/kubernetes.io/serviceaccount` (read-only) |
| security | non-root 65532, read-only root filesystem, `allowPrivilegeEscalation: false`, drop `ALL` capabilities, no added capabilities, `RuntimeDefault` seccomp, no host namespaces, `restartPolicy: Never` |
| retry | `backoffLimit` 3, `ttlSecondsAfterFinished` 3600; a Talos reboot kills the pod and the retry re-enters idempotently |

A `ValidatingAdmissionPolicy` + binding rejects any pod using the
`naslos-upgrader` ServiceAccount unless it runs exactly one container (and no
init or ephemeral containers) with a `ghcr.io/aessemops/naslos-api@sha256:`
image and `command == ["naslos-upgrade"]`, without lifecycle hooks, probes or
`envFrom`; it also pins the full flag allowlist and argument positions/values
(including the release-channel URL prefix, signature values, namespace and
release), the literal env allowlist, the volumes/mounts above, and the
non-root/read-only/drop-ALL security posture. This is defence in depth: the
account is cluster-admin because the Job drives Talos, Helm and cert-manager.

The API's Role in the release namespace grants only: Jobs
get/list/create/delete/patch, pods get/list, pods/log get, and `get` on the
`naslos-system-operation` ConfigMap.

### 7.4 Status and lock

`ConfigMap naslos-system-operation` (release namespace) has one `data.state`
JSON document. The upgrader writes it with `data` (not `stringData`), because
server-side apply rejects `stringData` on the typed ConfigMap schema:

```json
{"id":"…","op":"naslos","from":"0.3.0","to":"0.3.1","phase":"running",
 "steps":[{"name":"helm","status":"running","message":"…","startedAt":"…","finishedAt":""}],
 "message":"…","startedAt":"…","finishedAt":"","result":"","attempts":0}
```

`phase` is one of `pending`, `running`, `rebooting`, `succeeded`, `failed`. Any
active phase is the lock: `POST /api/system/operations` returns `409` while it
is present, and a second Job is never created. The ConfigMap lives in etcd, so
it survives API restarts and the Talos reboot.

### 7.5 Operations

**`naslos`** (run on the target image):

1. Re-download the pack, require the approved sha256, verify every member.
2. Preflight: profile `installer`, `to > from`; the API already checked the
   lock and that no app/Buddy job is running.
3. `talosctl etcd snapshot` to `/var/lib/naslos/backups/etcd-<ts>.db`; keep the
   last 3.
4. Converge prerequisites like the engine: apply local-path, apply the
   cert-manager CRDs server-side, `helm upgrade --install cert-manager
   --set crds.enabled=false` and the OVH webhook, then wait for their
   deployments.
5. Read the current release values, rebuild **only** the engine overrides
   (§7.6), and `helm upgrade naslos <pack chart> -f values.yaml -f
   values-installer.yaml -f overrides --reset-values --wait=false`. Then wait
   for OpenLDAP, Authelia, the API and the UI.
6. Verify every running workload image equals the pack's digest; on any
   failure `helm rollback naslos <previous revision>` and mark the operation
   failed.

**`talos`** (allowed only when the running Talos is older than the release pin):
preflight, etcd snapshot, then
`talosctl upgrade --image factory.talos.dev/metal-installer/<schematic>:<version>
--wait=false --drain=false`. In talosctl 1.15 the LifecycleService path pulls
and installs the image synchronously before issuing the reboot, so the
operation timeout (`TALOS_TIMEOUT`) MUST cover a slow pull; `--image` is
mutually exclusive with `--talos-version`/`--schematic-id`/`--secure-boot`.
The pod dies with the reboot. On retry, the operation re-reads
`talosctl get version`: target reached → wait for the node Ready and the agent
DaemonSet rollout (the agent is the pool-health source), patch
`machine.install.image` to the new installer image, succeed; still the old
version after a retry → the A/B slot rolled back → fail with the reason.

**`kubernetes`** (allowed only when Talos equals the release pin and the
running Kubernetes is older): preflight, etcd snapshot,
`talosctl upgrade-k8s --to <version> --dry-run`, then the real upgrade, then
verify the API server version. There is no automatic rollback; see
`operations.md`.

### 7.6 Override keys

The upgrader rebuilds exactly the keys `Naslos-Installer/internal/helm/helm.go`
`Overrides` owns; everything else comes from the new pack (the release stores
fully merged values, including old image digests, so reusing them would keep
old images):

```
domain
sso.domains
shares.discovery.name
openldap.host
api.talosConfigSecret
networkPolicy.nodeCIDR
networkPolicy.ingressPluginsCIDR
networkPolicy.nfsClientCIDR
```

`rust/api/src/upgrade/overrides.rs` is unit-tested against a merged-values
fixture; keep this list and `helm.Overrides` identical. The three
`networkPolicy` CIDR overrides preserve whichever form the release stores
(scalar string or CIDR list).

**Keys outside this list are API-owned, not installer-owned.** A web upgrade
renders `values.yaml` + `values-installer.yaml` from the new pack, so any
runtime toggle stored in Helm is reset to the pack's default (Buddy receive,
UPS, disaster-recovery config backup, scheduled SMART self-tests, first-run
setup state, server basics and remote access are API-owned). Such toggles MUST
live in the API's
versioned node-settings store on the state volume (`/var/lib/naslos/node-settings.json`,
`GET|PUT /api/system/settings`) and the chart MUST always render the capability.
A node-settings file survives the upgrade untouched; the API seeds it from the
chart-rendered legacy values only when the file does not exist yet.

**The upgrader MUST seed before it upgrades.** The web upgrader already reads the
current release (`helm get values`). Before `helm upgrade`, if
`/var/lib/naslos/node-settings.json` does not exist, it MUST write the seed from
*that* document (`buddy.enabled` / `buddy.receiveHostPath`), not from the new
pack's render. `overrides::rebuild` drops every `buddy.*` key and the installer
profile ships Buddy off, so seeding from the post-upgrade render would lose a
Helm-enabled receiver exactly on the path D1 exists for. (A fresh
`make install-vm` seeds from `NASLOS_BUDDY_SEED_*` on the API's first start.) The
seed records the legacy mountpoint; the startup reconciler resolves the dataset
name through the agent, so a custom `zfs set mountpoint` is not misread.

The eight keys above are therefore the only Helm-owned state, and
`KEYS`/`Overrides` MUST NOT grow to carry an API-owned setting.

Share links (FR-LINK, B1) follow the same rule: there is no installer/Helm
toggle. `node-settings.json` gains an API-owned `shareLinks` section (schema
v8) whose `enabled` and `publicReach` default `false` after upgrade, and the
API listener/Service port `8081` is always rendered. Share-link records and
the owned public DNS state live in `/var/lib/naslos/share-links.json` (mode
`0600`, atomic).

Per-dataset indexing (FR-RAG C2) is likewise API-owned state with no installer
key or pack field: `node-settings.json` schema **v9** adds `ai.datasets[]`
(settings: enable, embedding/answer connection+model, OCR languages, excluded
folders, max file size, monthly token cap; cloud consent names provider and
dataset) and `ai.connections[]` was added in v8. Index databases live at
`<dataset>/.naslos/index/index.sqlite` and are rebuildable from files.
Naslos ships no model runtime or GPU: the operator supplies a cloud provider
key or a reachable local Ollama/OpenAI-compatible server, enables a dataset
only after a dry scan and explicit provider+dataset cloud consent (for
embedding and answer text as applicable), and can bound cost with the monthly
token cap (the chunk cap remains fixed). The `naslos-files` image already
embeds the extractor sidecar (`--extract-server` in the same image) and its
Tesseract/Poppler/`sqlite-vec` 0.1.9 tooling; the chart mounts no data volume
into it. `files.extractor.resources` has chart defaults and is not an
installer-preserved key. Rolling back one schema step requires
restoring the pre-migrate `node-settings.json` backup (or removing the newer
section and lowering `version` by one) before the older API starts; user
files, `share-links.json` and `.naslos/index/` are untouched.

### 7.7 API surface

| Route | Methods | Notes |
| --- | --- | --- |
| `/api/system/version` | GET | running Naslos/chart/Talos/Kubernetes, release pins, profile, `upgradable` |
| `/api/system/settings` | GET, PUT | API-owned node settings (D1); admin-only, audited; survives a web upgrade |
| `/api/system/updates` | GET | cached check, candidate, stepping decision, notes URL |
| `/api/system/updates/check` | POST | run a check now (admin) |
| `/api/system/operations` | POST | `{op, version?}` → `202 {operationId}`; `409` lock/job conflict; `412` precondition |
| `/api/system/operations/current` | GET | status JSON plus the Job pod's log tail |
