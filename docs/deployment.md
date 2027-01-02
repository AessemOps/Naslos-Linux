# Deployment

For the end-user install, first-setup and recovery walkthrough, see the
[user manual](user-guide.md).

## Prerequisites

| Tool | Version |
| --- | --- |
| [talosctl](https://www.talos.dev/latest/talosctl/installation/) | 1.15+ |
| [kubectl](https://kubernetes.io/docs/tasks/tools/) | current |
| [helm](https://helm.sh/docs/intro/install/) | current |
| docker / podman | current |
| node | 20+ (build ui) |

### App install prerequisites

- **`make crds`** installs both the Traefik and the cert-manager CRDs. The app
  routing layer needs the Traefik CRDs; the SSL page is gated on the
  cert-manager CRDs.
- **Per-app isolation.** With `apps.isolation.enabled=true` (VM and installer
  overlays) the chart creates `apps.isolation.namespaces` baseline and
  `apps.isolation.privilegedNamespaces` privileged app namespaces, each with PSA,
  a quota (`apps.isolation.quota.*` for the baseline pool), a default-deny
  NetworkPolicy and the reduced Helm/API RoleBindings.
  New installs are assigned a free namespace and get one PV/PVC per selected
  dataset (`naslos-app-data` StorageClass). Legacy records stay in
  `naslos-apps` until reinstalled. See `docs/datasets-isolation.md`.
  The chart provisions a pool larger than the usable default: the API hands out
  only the first `apps.isolation.defaultLimit` slots (20) and the owner can
  raise or lower that limit up to the provisioned count (`32`) from
  **Apps → Installed**, no platform upgrade needed. The choice is persisted in
  `APPS_POOL_CONFIG` (`/var/lib/naslos/app-pool.json`) and survives upgrades.
  When every usable slot is taken, an install fails with
  `no free app namespace slot is available (limit N of M provisioned); raise the
  limit in Apps → Installed`. Growing the provisioned pool itself needs a chart
  change (raise `apps.isolation.namespaces`) and a platform upgrade.
- **Dataset exposure (legacy).** `apps.datasets.hostPath` (default `/var/mnt`) is
  mounted into legacy baseline apps. Fresh installs and the production VM
  overlay set `apps.datasets.enabled=false` and use only per-app claims, so the
  shared root is not rendered at all: VM datasets (`<pool>/vms`), the Buddy
  store and every other sibling under `/var/mnt` stay outside any app-visible
  volume. Installs that deliberately keep the legacy claim still get the chart
  guards: it refuses `/`, `/var`, `/etc`, `/home`, `/root`, `/usr`, `/system`,
  and refuses a Buddy store nested inside the root unless
  `apps.datasets.allowBuddyStore=true`. See `docs/datasets-isolation.md` for the
  per-app isolation design.
- **Catalog tracking and pinning.** By default the VM and installer overlays
  leave `apps.officialSource.commit` empty, so the API follows the configured
  channel branch (`main`) and a catalog refresh picks up new charts without a
  release. Set it to a full 40-character SHA when a reproducible/audited
  catalog is required: the API then checks out exactly that commit and fails
  the sync if `HEAD` differs (SEC-2026-D6). Source definitions loaded from
  `sources.json` can carry the same field.
- **App-install identity.** The chart creates a `naslos-helm` ServiceAccount
  and token Secret in the release namespace, bound to a namespaced Role in
  `naslos-apps` that excludes Traefik, cert-manager and RBAC writes. Helm uses
  that token (`HELM_SA_TOKEN_FILE`/`HELM_SA_CA_FILE`); routing/certs/exec keep
  using the API's own ServiceAccount (SEC-2026-D1/D4).
- **Version lockstep.** The installer release version MUST equal the Naslos
  version (`vX.Y.Z` ↔ `naslos-vX.Y.Z`); an installer-only patch is refused by
  the installer workflow. If the installer engine needs a fix, bump the Naslos
  patch, release the pack, and rebuild the installer at that version.
- **Installer dispatch token.** If the release run fails with `401 Bad
  credentials` at "Dispatch the installer rebuild", rotate
  `INSTALLER_DISPATCH_TOKEN` in the repository secrets, then run
  `scripts/dispatch-installer.sh vX.Y.Z` (or re-run the release workflow). The
  pack is already attached to the release; only the installer rebuild is
  missing.
- **cert-manager + the OVH webhook.** `make install-vm` installs both as
  prerequisites (`make cert-manager`, then `make cert-manager-webhook-ovh`) in
  the `cert-manager` namespace, outside the `naslos` default-deny policies. The
  desktop installer ships the same two charts plus the cert-manager CRDs in its
  install pack and provisions them during the install
  ([installer-contract.md](installer-contract.md) §2.1), so a fresh install can
  issue trusted certificates without a follow-up `helm` run. OVH
  is not a cert-manager built-in DNS-01 solver, so OVH certificates need the
  webhook, and the OVH API token must grant
  `GET/POST/PUT/DELETE /domain/zone/<zone>/*` (the `/status`, `/record` and
  `/refresh` subpaths). The chart's optional `certManager.enabled` subchart is
  an alternative for non-VM installs; the webhook is still required for OVH.
  Without them, apps still install and route; only ACME certificates are
  unavailable.
- **Wildcard DNS** for app subdomains: point `*.<domain>` at the node
  (router/dnsmasq/registrar). Without it, `<app>.<domain>` does not resolve.
- **A chart repository** with `apps/<name>/` entries (see
  [app-catalog.md](app-catalog.md)). Seed the official one with
  `apps.officialSource.url`; for SSH, create the deploy-key Secret first
  (see the Operational notes in [app-catalog.md](app-catalog.md)).
- **Pod egress to the git host.** The API clones repositories itself, so set
  `networkPolicy.gitEgress: true` (already on in `values-vm.yaml`) to allow
  outbound git (HTTPS 443 / SSH 22 / git:// 9418). The default target is
  `0.0.0.0/0`; narrow `networkPolicy.gitEgressCIDRs` for an air-gapped or
  egress-restricted network. `apps.officialSource.channels` maps channels to
  branches (e.g. `{Prod: main}` for a repository with only `main`).
- **Cilium node access (R5).** The `naslos-allow-host` policies grant
  node-local services only on 6443 (API server), 10250 (kubelet) and 50000
  (the upgrader's `talosctl`); the hostNetwork agent `:9090` and vmd `:9091`
  listeners are granted to the API pod alone by `naslos-api-host-egress`.
  `naslos-files` (`:9092`) is pod-network (never `hostNetwork`); its ingress
  policy `naslos-files-ingress` allows only the API pod (and kubelet probes
  when `probeCIDR` is set). The optional host
  firewall (`networkPolicy.cilium.hostFirewall`) follows the same split and
  additionally admits public 80/443 from `networkPolicy.publicIngressCIDR`
  and NetBird peers from `networkPolicy.netbirdCIDR` (default
  `100.64.0.0/10`) on 443 and 50000 for the dashboard/Talos API rescue
  (FR-NB-10/11); keep it off unless you have console access (see the template
  header).
- **VM LAN bridge (FR-VMT-04, opt-in).** By default the node has no bridge,
  `virt.lanBridges` is empty and VM networking is NAT-only; the base machine
  config and the install pack never create a host link. To give guests their
  own LAN addresses, create a Talos `BridgeConfig` link first (a bridge with no
  address over a dedicated second NIC or a VLAN sub-interface; the optional
  pack member `machine-config/vm-lan-bridge.yaml` or the day-2 runbook in
  [vm-lan-bridge.md](vm-lan-bridge.md) §6 — the primary-uplink variant needs
  console access, `--mode=try`, saved config and MAC pinning), then add that
  bridge name to `virt.lanBridges`. The chart then renders the deny-by-default
  `qemu-bridge-helper` ACL (`/etc/qemu/bridge.conf`, one `allow <name>` per
  entry) and passes `VMD_LAN_BRIDGES`; the supervisor image ships
  `qemu-bridge-helper`; the pod gains no new host mount or privilege (only a
  pod-local `emptyDir` at `/dev/net` is added; it shadows any host
  `/dev/net/tun`, so vmd creates the tun node there with `mknod` and the host
  `/dev` is never written). Remember a
  LAN guest is a plain peer on the physical LAN (outside Traefik/Authelia, can
  reach other LAN hosts) and the host firewall is a separate opt-in.
- **Datasets for apps.** `apps.datasets` publishes the host datasets root
  (default `/var/mnt`) as a static RWX `naslos-datasets` PV/PVC that baseline
  apps mount, because PSA `baseline` forbids `hostPath` in `naslos-apps`.
- **AI model connections (FR-RAG-03).** The chart always renders
  `naslos-api-ai-egress` (no Helm toggle): TCP 443 to public provider
  endpoints, TCP to `networkPolicy.nodeCIDR` (the LAN own-server opt-in, kept
  reachable across web upgrades because it comes from the installer profile)
  and TCP to the Naslos app namespaces. The deployment passes the same lists to
  the API as `AI_PRIVATE_CIDRS`, `AI_CLUSTER_CIDRS`, `AI_APP_NAMESPACES` and
  `AI_CLUSTER_DOMAIN`; the API resolver enforces the real SSRF policy at
  connect time (loopback, metadata, node IP and other cluster addresses are
  refused even with the opt-in). **Naslos ships no model runtime or GPU
  support:** the operator supplies either a cloud provider API key (OpenAI,
  Mistral, Gemini or OpenRouter) or a reachable local Ollama/OpenAI-compatible
  server (LAN address in `networkPolicy.nodeCIDR` or a Naslos app-namespace
  Service, with the explicit private-network opt-in in Settings → Model
  connections). Per-dataset indexing is off until an admin enables it after a
  dry scan, explicit provider+dataset cloud consent for any cloud text flow,
  and the optional monthly token cap; the chunk cap
  (`min(100000, floor(38400000 / dimension))`) bounds index storage. See
  [search.md](search.md).
- **UPS NUT client egress (FR-UPS-05).** The optional network NUT client
  (see [ups.md](ups.md)) needs `networkPolicy.upsCIDR` set to the UPS host's
  CIDR (`/32` for a single host); the default empty value emits **no** egress,
  so a saved UPS target cannot connect. This is operator chart config, not an
  installer key (D1 keeps the installer override set at its eight keys): a web
  upgrade re-renders values, so the CIDR resets to empty unless it is in the
  operator's profile/values overlay. Keep it there to retain UPS egress across
  upgrades.


## Images

The 10 CI images are listed in `.github/image-matrix.json`; 9 are chart images
(everything except the standalone `buddy-receiver`):

| Image | Where it comes from |
| --- | --- |
| `ghcr.io/aessemops/naslos-api` | `.github/image-matrix.json` → `rust/api/Dockerfile` |
| `ghcr.io/aessemops/naslos-agent` | `agent/Dockerfile.rust` |
| `ghcr.io/aessemops/naslos-ui` | `ui/Dockerfile` |
| `ghcr.io/aessemops/naslos-samba` | `samba/image/Dockerfile` |
| `ghcr.io/aessemops/naslos-nfs` | `nfs/image/Dockerfile` |
| `ghcr.io/aessemops/naslos-terminal` | `terminal/image/Dockerfile` |
| `ghcr.io/aessemops/naslos-openldap` | `openldap/image/Dockerfile` |
| `ghcr.io/aessemops/naslos-vmd` | `vmd/Dockerfile` |
| `ghcr.io/aessemops/naslos-files` | `files/Dockerfile` |
| `ghcr.io/aessemops/naslos-buddy-receiver` | `rust/api/Dockerfile.receiver` (standalone; not in the chart) |

The GHCR packages are public, so a node needs no `imagePullSecret`. Pull a
specific build by its immutable `:sha-<commit>` tag (a dry-run release) or by
the digest a real release pins. `values-vm.yaml` carries the `sha-<commit>` tags
for the current node; a fresh image needs a new tag because the chart pulls with
`IfNotPresent`. There is no local/private registry in the install path.

### Pinning a digest (recommended for a real release)

A tag is mutable. The chart pulls with `IfNotPresent`, so `helm upgrade` after a
retag can keep running old code (NAS-022). Pin the exact image instead:

```bash
# Digests of the images a release built (or a dry run pushed as :sha-<commit>)
docker buildx imagetools inspect ghcr.io/aessemops/naslos-api:sha-<commit>
```

then set `<component>.image.digest=sha256:…` (or the release pack, which pins
every image by digest). `digest` accepts the value with or without the `sha256:`
prefix and takes precedence over `tag`; leave it empty to keep the tag behaviour.
**A pinned digest wins over a tag on the next upgrade too** — with
`--reuse-values` the stored digest is kept, so switching back to tags needs an
explicit `--set api.image.digest=` (empty). `openldap.image` is a full image
reference, so pin it there directly (`repo@sha256:…`).

R-035: the build inputs are pinned too. Every Dockerfile base image is
`tag@sha256:…` (Debian bookworm/trixie slim, Alpine 3.25, the Rust and Node
images, nginx-unprivileged), `bootstrap/local-path/local-path-storage.yaml`
pins both the provisioner and its busybox helper, and every GitHub Action is
referenced by commit SHA. `scripts/check-release-version.sh` walks
`values.yaml`, `values-installer.yaml` and `values-vm.yaml` and checks every
`image`/`provisionerImage` reference, including `@sha256:` and
`image.digest` forms; a naslos image tag must equal `appVersion` and an
unpinned non-naslos image fails the guard. The release guard also requires a
`vX.Y.Z` tag to point at a commit already on `master`. Residual: digest pins
are updated by hand (there is no automated digest-update workflow), so a
refresh means editing the Dockerfile digest and re-running the image build;
the release pack remains the authoritative per-release digest map.

## GHCR images + release tags

Every Naslos image lives in GHCR. A **release** publishes the same images
publicly (with immutable digests) so the desktop installer's node and the VM pull
them anonymously; a dry run publishes `:sha-<commit>` only:

- `.github/workflows/ci.yml` runs on every PR/push to `master`: an `audit` job
  running the full `scripts/audit.sh` sweep (with `helm`, PyYAML and the UI
  deps; `gitleaks` is not installed in this job), a separate `gitleaks` job
  (the MIT CLI: working-tree `gitleaks dir` plus the `gitleaks git` history
  scan), a `supply-chain` job (`cargo audit`, `cargo deny`, `trivy fs`), a
  no-push Docker build of all 10 images with a Trivy HIGH/CRITICAL gate and a
  CycloneDX SBOM per image, and a local install-pack build.
- `.github/workflows/release.yml` runs on a strict-semver **`vX.Y.Z`** tag:
  `guard` (the tag must equal `charts/naslos/Chart.yaml` `version`/`appVersion`
  and `ui/package.json` `version`; `scripts/check-release-version.sh` also
  requires every image tag in `values.yaml`, `values-installer.yaml` and
  `values-vm.yaml` to match `appVersion`, plus the `release.naslosVersion`/
  `chartVersion` facts; the tag must point at a commit on `master`, and a
  `publish=true` release refuses stale digests in `values-vm.yaml`) → build +
  push all 10 images to `ghcr.io/aessemops/naslos-*` (linux/amd64) → build the
  install pack with all 9 chart images **pinned by digest** (FR-INSTALL-13) →
  require green `audit`/`supply-chain`/`gitleaks` check runs for the commit,
  verify the pack checksum → attach the pack to the GitHub release → dispatch
  `AessemOps/Naslos-Installer` (`naslos-release`). `publish=true` is rejected on
  `workflow_dispatch`, so a dry run cannot mint a release tag; release runs are
  serialized globally.
- **Never push a throwaway `vX.Y.Z` tag**: `Naslos-Installer` resolves the
  newest strict-semver tag and would treat it as the release. Test with
  Actions → `release` → Run workflow (`version=0.1.0`, `publish=false`), which
  pushes only the immutable `:sha-<commit>` tag, builds the digest-pinned pack
  and uploads it as an artifact without touching the release, the mutable
  `:<version>` tag, or the installer dispatch. If a `vX.Y.Z` run fails before
  attaching the pack, delete the tag before retrying so the installer cannot
  resolve a packless tag.
- **Operator prerequisites** (not code): the `INSTALLER_DISPATCH_TOKEN` secret
  (fine-grained PAT with `Contents: read and write` on
  `AessemOps/Naslos-Installer`; without it the dispatch is skipped), and the
  9 chart GHCR packages made **public** (one-time, per package → Settings →
  visibility), including `naslos-files` (the 0.9.0 file/search wave). `GITHUB_TOKEN` with
  `packages: write` can publish but cannot change package visibility, so a
  `publish=true` release verifies anonymous pullability and fails if a package
  is still private. The image *tags* also live in GHCR as
  `naslos-<component>:<version>` and `:sha-<commit>`; the pack pins the immutable
  digests.
- **Same-version installer rule:** the installer release version MUST equal the
  Naslos version (`vX.Y.Z` ↔ `naslos-vX.Y.Z`, app and engine `X.Y.Z`). Never
  publish an installer-only patch; bump Naslos, release `vX.Y.Z`, then rebuild
  the installer at `X.Y.Z`.

### Release checklist (operator)

Nothing is tagged, published, or deployed by merging a release PR; the operator
approves each publishing/deployment step. Before the 1.0.0 cut, complete the
candidate readiness gates in [1.0.0-candidate.md](1.0.0-candidate.md) (drills,
soak, N-1 upgrade/rollback, operator approvals); the 1.0.0 version bump comes
after those gates, not with these docs.

1. On a release branch, bump `Chart.yaml` `version`/`appVersion`,
   `ui/package.json` (+ lockfile), every chart image tag in
   `values.yaml`/`values-installer.yaml`/`values-vm.yaml`, and `values-vm.yaml`
   `release.*`; clear the overlay's digest pins in the release commit. Run
   `scripts/check-release-version.sh X.Y.Z`, `sh scripts/audit.sh`, both
   `helm lint` profiles, and `make -n install-vm`.
2. Confirm the 9 chart GHCR packages (including `naslos-files`) are public and
   `INSTALLER_DISPATCH_TOKEN` is set.
3. Merge the release PR to `master`, then create and push `vX.Y.Z` from that
   commit (never a throwaway semver tag). The guard rejects a tag that does not
   point at `master` or does not match the version/image tags (check with
   `scripts/check-release-version.sh X.Y.Z`), requires strict semver
   `vX.Y.Z`, and refuses stale `values-vm.yaml` digest pins on a real release.
4. Watch `release` publish the 10 images, build/verify the digest-pinned pack,
   attach it to `vX.Y.Z`, and dispatch `AessemOps/Naslos-Installer`. Confirm the
   same-version `naslos-vX.Y.Z` installer release (never an installer-only
   patch), then open the follow-up pin PR recording the published digests in
   `values-vm.yaml`.
5. Before deploying to a node, take a backup/snapshot and get explicit
   operator/user approval. For the 0.9.0 wave also rotate `naslos-openldap-tls`
   before upgrading an older node so its SAN includes the cross-namespace
   OpenLDAP service FQDN `naslos-openldap.<release-ns>.svc.cluster.local`
   (steps and required restarts: [operations.md](operations.md#090-rollout-notes)).
   After an approved deploy, verify
   `kubectl -n naslos rollout status deploy/naslos-api`, `deploy/naslos-files`
   readiness, `/api/health`, and the relevant Playwright/live drills. Share
   links and per-dataset indexing stay off until an admin enables them; model
   connections need operator-supplied cloud keys or a local
   Ollama/OpenAI-compatible server, and cloud indexing/Ask requires explicit
   provider+dataset consent (plus the token cap). The release workflow never
   deploys to a node; before cutting 1.0.0, complete the gates in
   [1.0.0-candidate.md](1.0.0-candidate.md).

### Image footprint (2026-10-24 audit)

| Image | Base | Size | Why it cannot be smaller (yet) |
| --- | --- | --- | --- |
| `naslos-api` | Alpine | ~375 MB | ~246 MB is the three pinned CLIs (`talosctl` 118, `helm` 66, `kubectl` 62) the API shells out to, plus `git`/`openssh-client` for chart sources. A native Talos gRPC client would remove `talosctl` (the largest item) — a code change, not a base swap. |
| `naslos-agent` | scratch + static busybox | ~8 MB | Static musl binary; busybox supplies the `chroot` the agent uses to run host `zpool`/`zfs`. |
| `naslos-ui` | nginx-unprivileged alpine-slim | ~31 MB | Static assets; the slim variant drops the unused dynamic nginx modules. |
| `naslos-terminal` | Alpine | ~53 MB | The admin toolset (bash, e2fsprogs, util-linux, iproute2, iputils, bind-tools, curl, less, nano, jq); no unused `procps`/`tini`. |
| `naslos-samba` | Debian slim | ~264 MB | Samba + VFS modules; Debian is required because musl has no NSS module loading, so `libnss-extrausers` (the LDAP uid mirror) cannot work on Alpine. |
| `naslos-nfs` | Debian slim | ~153 MB | NFS-Ganesha + VFS FSAL (not packaged for Alpine). |
| `naslos-openldap` | Debian slim | ~213 MB | slapd + the Debian entrypoint paths/schema layout. |
| `naslos-vmd` | Debian bookworm slim | (measure on first build) | QEMU/KVM supervisor from `rust/vmd/`; needs the bookworm runtime for the QEMU/NAT helpers. |
| `naslos-buddy-receiver` | distroless static | ~17 MB | Static binary, no shell; the image is already minimal. |
| `naslos-files` | Debian slim | (measure on first build) | Root file broker from `rust/files/` plus the unprivileged extractor sidecar (A1/A2/A3/B1/C2); runtime adds pinned Tesseract 5.3 with nine OCR language packs and Poppler (`pdftotext`/`pdftoppm`/`pdfinfo`); SQLite/`sqlite-vec` 0.1.9 are compiled into the binary. |

The Debian images run `apt-get dist-upgrade` on purpose (security pocket) and
`--no-install-recommends`; packages nothing in the entrypoints/config uses are
not installed (e.g. `smbclient`, `avahi-utils`, `nfs-common`, `procps`).

## Make targets

| Target | What it does |
| --- | --- |
| `make all` | Build the agent and UI |
| `make agent` | `cargo build --release -p naslos-agent` (rust workspace) |
| `make ui` | `npm install && npm run build` (ui dir) |
| `make images` | Build all Naslos container images locally |
| `make push-images` | Push all Naslos container images to `REGISTRY` |
| `make image-digests` | Print each image's digest, for pinning with `*.image.digest` |
| `make bootstrap` | Bundle installer ISO/schematic tar |
| `make bootstrap-vm` | Generate the single-node VM Talos config |
| `make crds` | Apply Traefik CRDs from `helm show crds traefik/traefik` and the cert-manager CRDs |
| `make cert-manager` | Install cert-manager in the `cert-manager` namespace (CRDs come from `make crds`) |
| `make cert-manager-webhook-ovh` | Install the OVH DNS-01 webhook in `cert-manager` (group `ovh.naslos.local`) |
| `make install` | `helm dependency update && helm upgrade --install naslos charts/naslos -n naslos --create-namespace` (does **not** install cert-manager) |
| `make install-vm` | `make install` with the VM values **and its prerequisites** (`crds`, `cert-manager`, `cert-manager-webhook-ovh`, `local-path`, `naslos-talosconfig`, then a preflight that fails closed): Traefik on hostPort 80/443 with Authelia forwardAuth (see below). Requires `VM_IP=<node-ip>` (no default). This is the only posture |
| `make install-pack` | Build `dist/naslos-install-pack-<version>.tar.gz` for the desktop installer (FR-INSTALL; [installer-contract](installer-contract.md)) |
| `make uninstall` | `helm uninstall naslos -n naslos` |
| `make dev-cluster` | `talosctl cluster create --name naslos-dev` from the rendered schematic |

## Install flow

```bash
# 1. Image Factory schematic (ZFS + NetBird extensions)
make bootstrap

# 2. (Local dev) spin a cluster
make dev-cluster

# 3. Apply Traefik CRDs (required before first Helm install)
make crds

# 4. Install Naslos
make install

# 5. Access the UI
kubectl port-forward -n naslos svc/naslos-ui 8080:80
```

## Single-node VM deployment (e.g. 192.168.1.96)

For a bare-metal or virtual-machine Talos node without a cloud LoadBalancer,
use the VM-specific bootstrap and install targets.

### 1. Get images

Images are built and published by CI, not on the node or the operator's
workstation. Either consume a released `:X.Y.Z` image (digest-pinned by the
install pack) or run Actions → `release` → Run workflow with `publish=false`
to publish immutable `:sha-<commit>` tags for the current `master`, then put
those tags in `charts/naslos/values-vm.yaml` (all nine images from the same
commit). A new commit means new tags: the chart pulls with `IfNotPresent`.

The packages are public, so no registry login is needed on the node or the
build host. There is no local/private registry fallback.

### 2. Generate the VM Talos config

```bash
make bootstrap-vm
```

This writes:

- `bootstrap/vm/controlplane.yaml` — single-node control-plane machine config
  with the Naslos ZFS installer image and `192.168.1.96` as the cluster endpoint.
- `bootstrap/vm/talosconfig` — `talosctl` configuration.

### 2. Install Talos on the VM

Boot the VM from the Talos ISO (the Naslos ZFS + NetBird schematic), then run:

```bash
# Apply the machine config to the still-insecure installer
export TALOSCONFIG=bootstrap/vm/talosconfig
talosctl apply-config --insecure --nodes 192.168.1.96 --file bootstrap/vm/controlplane.yaml

# Bootstrap etcd / Kubernetes
talosctl bootstrap --nodes 192.168.1.96 --endpoints 192.168.1.96

# Wait for the node to be ready
talosctl --nodes 192.168.1.96 health
```

### 3. Install Naslos on the VM

After bootstrapping, fetch Kubernetes credentials and deploy the cluster
storage. OpenLDAP (Secrets, StatefulSet, bootstrap Job, backup CronJob) is part
of the chart now, so there is no separate step for it:

```bash
# Make kubectl/helm talk to the new cluster
talosctl kubeconfig --nodes 192.168.1.96 --endpoints 192.168.1.96 -f ~/.kube/config

# `make install-vm` does this for you (targets `local-path` and
# `naslos-talosconfig`, both idempotent). To prepare a node by hand:
kubectl apply -f bootstrap/local-path/local-path-storage.yaml
kubectl wait --for=condition=ready pod -l app=local-path-provisioner -n local-path-storage --timeout=120s
kubectl label ns local-path-storage pod-security.kubernetes.io/enforce=privileged --overwrite
kubectl patch storageclass local-path \
  -p '{"metadata":{"annotations":{"storageclass.kubernetes.io/is-default-class":"true"}}}'
```

Then install Naslos. `VM_IP` is required: it both fills the endpoint in the
`naslos-talosconfig` Secret the API mounts and identifies the node:

```bash
make install-vm VM_IP=<node-ip>
```

A missing `VM_IP`, `local-path` StorageClass or `naslos-talosconfig` Secret
fails the preflight with the exact target to run; the Helm upgrade is never
attempted half-provisioned (R-068).

If you used a custom registry/tag, pass the overrides to Helm:

```bash
make install-vm VM_IP=<node-ip> HELM_FLAGS="\
  --set api.image.repository=docker.io/myuser/naslos-api \
  --set api.image.tag=latest \
  --set agent.image.repository=docker.io/myuser/naslos-agent \
  --set agent.image.tag=latest \
  --set ui.image.repository=docker.io/myuser/naslos-ui \
  --set ui.image.tag=latest"
```

### Web upgrader on a make-install node

The chart carries the full upgrader wiring (ServiceAccount, cluster-admin
binding, admission policy, Role). It renders only when `release.profile` is
set; a plain `make install-vm` leaves it off and the System page reports
versions with Upgrade disabled.

The production profile (`charts/naslos/values-vm.yaml`) sets
`release.profile: installer` plus the running Naslos/chart/Talos/Kubernetes
versions and schematic id, so the API polls releases and the System page can
apply them. Bump those facts with every deployed release; without them the
updater will not start (`Checker::from_env` ignores a non-installer profile).

The operation itself runs in a Job (`naslos-system-op-*`) as the
`naslos-upgrader` cluster-admin ServiceAccount. Its admission policy
(`system-upgrade.yaml`) pins the exact surface the binary needs: the published
API image, `command: ["naslos-upgrade"]`, the documented flags and env names,
no lifecycle/probes/envFrom, no init/ephemeral containers, no host namespaces,
no added capabilities, a non-root read-only container, and the Talos Secret /
state claim named by the chart values. The argument **values** are pinned too
(a flag-name allowlist alone would let a Job creator point the cluster-admin
operation at an arbitrary pack): `--pack-url`/`--pack-sig-url` must live under
the release channel derived from `system.updates.source` (a GitHub source maps
to its `github.com/<owner>/<repo>/releases/download/` prefix, a mirror source
to its https host), `--pack-file`/`--pack-sig-file` may only be the API's
cached path (and only in signature mode with the state claim, see below), and
`--namespace`/`--release` must be the chart values. The Job also receives
`SYSTEM_UPDATES_SOURCE` so its own download host check accepts a mirror
channel. The API server
injects the ServiceAccount token projection before admission; the policy admits
exactly that volume and mount (`kube-api-access-*`, three pinned sources,
mounted at `/var/run/secrets/kubernetes.io/serviceaccount`) and nothing
broader. Any other Job using that ServiceAccount is denied. Changing
`SYSTEM_UPDATES_SOURCE` outside the chart value makes the policy deny the Job,
so override the value instead of only the environment.

**Pack trust anchor.** The release pipeline supports opt-in detached Ed25519
pack signing (`scripts/sign-install-pack.py`) once the operator configures
`PACK_SIGNING_KEY` in GitHub Actions Secrets and commits the matching base64
public key into `values.yaml` `system.updates.packPubkey`. Until that cutover
is enabled, releases publish only `naslos-install-pack-<version>.tar.gz` and
`.sha256` (no `.sig` asset). The state volume is also mounted read-write by the
API pod that builds the Job, so a cached `pack-<version>.tar.gz` at the pinned
path is only trusted as far as the API pod is trusted. The policy therefore
does **not** hand the Job the cached pack unless a signature key is configured:

- **Default (no `system.updates.packPubkey`):** the Job runs the 20-argument
  URL layout with empty `--pack-sig-url`/`--pack-pubkey` (regardless of
  `api.sharesConfig.enabled`). It downloads the pack from the channel-pinned
  release URL and the admission policy rejects any `--pack-file`. A compromised
  API can then only choose among *published* packs of the configured channel —
  it cannot substitute its own charts. This is the trust anchor that remains
  without signing infrastructure.
- **Signature mode (`system.updates.packPubkey` set):** the chart passes the
  key (trimmed) to the API as `SYSTEM_UPDATES_PACK_PUBKEY`, the API hands it to
  the Job, and the policy pins that exact value, requiring a non-empty channel
  `--pack-sig-url`. With `api.sharesConfig.enabled` the policy also requires
  the 24-argument cached-pack layout: the Job re-verifies the cached pack and
  `.sig` against the pinned key, so a compromised API cannot fabricate content
  at the pinned path. Without the state claim the Job keeps the 20-argument
  layout and downloads both the pack and its signature from the channel, still
  verified against the pinned key. Signature mode requires the channel to
  publish `<pack>.tar.gz.sig`; a release without one is refused by the update
  check (fail closed).

**Pack handoff (why the upgrade may not re-download).** The update check
downloads the release pack, verifies its sha256 (and detached Ed25519 signature
when `SYSTEM_UPDATES_PACK_PUBKEY` is configured) and caches it on the state
volume at `/var/lib/naslos/updates/pack-<version>.tar.gz` plus `.sig`. In
signature mode with `api.sharesConfig.enabled` the Job mounts the same
`naslos-shares-config` claim at `/var/lib/naslos` and reads that already-verified
file, re-checking the approved sha256 and signature before extracting; a cached
file that does not match fails the operation instead of falling back. Without a
key (or without the state claim) the Job does not read the cache and downloads
the pack from the channel-pinned URL instead (the `naslos-system-op-egress`
policy admits HTTPS `443` for exactly that; `SYSTEM_UPDATES_SOURCE` reaches the
Job so a mirror channel's URL passes its host check). Downloads never follow
more than five redirects and every hop must stay on the update source or a
GitHub asset host; the body is streamed under a 512 MiB cap after a
`Content-Length` check.

Signature enforcement is fail-closed: a release that publishes `.sig` requires
`SYSTEM_UPDATES_PACK_PUBKEY`, and a configured key requires every release to be
signed.

**Failure handling.** A failed Helm upgrade, a workload that does not become
ready, or a pack-digest mismatch on the *running* pods all roll the release
back to the previous Helm revision (FR-UPD-06). The workload gate waits for the
API, UI, OpenLDAP, Authelia, the terminal and the agent/samba/nfs DaemonSets;
a workload the chart did not render (SMB/NFS disabled, terminal off) is skipped
instead of failing the upgrade. The image check reads only live pods (pods
being deleted by the rollout are ignored, so their old digest is not drift) and
runs after every one of those workloads has been waited for. A rollback failure
is reported in the operation log with the revision to restore manually.

### 4. Access the UI

The UI is reached through the proxy only:

```
https://naslos.local
```

### Automated deployment script

`scripts/deploy-vm.sh` is the historical fresh-node bootstrap helper (config
generation, apply, bootstrap, install). It now defaults to GHCR and does not
push images; for an existing node use `make install-vm` with
`charts/naslos/values-vm.yaml`, which is the supported path. Review it before
running:

```bash
chmod +x scripts/deploy-vm.sh
./scripts/deploy-vm.sh
```

Override the registry and/or secret as needed:

```bash
REGISTRY=docker.io/myuser REGISTRY_HTTP_SECRET=mypassword IMAGE_TAG=latest \
  ./scripts/deploy-vm.sh
```

> Grafana was **removed** on 2026-09-19 (AUDIT-H4: it shipped a committed default
> admin password and was unused). The LDAP credentials are no longer committed:
> the chart generates the admin password and the LDAP service credential on
> first install and preserves them across upgrades (`naslos-openldap` Secret,
> AUDIT-H1/NAS-010).

### Files added for the VM

| Path | Purpose |
| --- | --- |
| `bootstrap/vm/naslos-vm.yaml` | Machine-config patch for the VM installer/network/cluster |
| `bootstrap/vm/controlplane.yaml` | Generated by `make bootstrap-vm` |
| `bootstrap/vm/talosconfig` | Generated by `make bootstrap-vm` |
| `charts/naslos/values.yaml` | Helm values: ClusterIP Traefik, chart-generated OpenLDAP Secrets, auth/ingress defaults (ZFS LocalPV and the bundled ntfy chart were removed). The chart installs **no** storage provisioner: `local-path` comes from `deploy-vm.sh`/the installer pack |
| `charts/naslos/values-vm.yaml` | Helm override for the VM: `naslos.local`, Traefik hostPort 80/443, ingress + Authelia on, registry image tags |
| `charts/naslos/values-installer.yaml` | Installer profile: published image repository base, no private registry (FR-INSTALL). Its in-tree image tags must equal `Chart.yaml` `appVersion`, as must those in `values.yaml`; `scripts/check-release-version.sh` enforces both (a released pack then rewrites the installer tags to digests) |
| `bootstrap/installer/naslos-installer.yaml.tmpl` | Parameterised machine-config patch shipped in the install pack |
| `scripts/deploy-vm.sh` | One-shot VM deployment script |
| `scripts/build-install-pack.sh` | Builds `dist/naslos-install-pack-<version>.tar.gz` |
| `rust/api/Dockerfile`, `rust/api/Dockerfile.receiver`, `agent/Dockerfile.rust`, `ui/Dockerfile` | Container image builds for Naslos components |

### Fixes baked into the deployment (learned the hard way — do not remove)

| Fix | Where | Why |
| --- | --- | --- |
| ZFS + NetBird installer `factory.talos.dev/metal-installer/e9b08940…0c21:v1.15.0` in `machine.install` | `bootstrap/vm/naslos-vm.yaml` | This is the Image Factory image for `bootstrap/schematic/naslos.yaml` (the official `siderolabs/zfs` and `siderolabs/netbird` extensions; NetBird stays inert until configured). Pinned to v1.15.0 (the current release target; the node is upgraded from the web UI in the same release). `metal-installer` is the platform-specific path; in 1.15 `gen config` defaults `--install-image` to its own stock schematic, so the patch still overrides it. Storage for Kubernetes PVCs is local-path; ZFS pools are agent-managed. |
| `EtcdMemberConfig` carrying `advertisedSubnets`/`listenSubnets` instead of `cluster.etcd` | `bootstrap/vm/naslos-vm.yaml`, `bootstrap/installer/naslos-installer.yaml.tmpl` | Talos v1.15 emits `EtcdCAConfig` + `EtcdMemberConfig` and rejects a legacy `cluster.etcd` block alongside them. The pins keep `wt0` out of etcd peer URLs (FR-NB-12). |
| `machine.systemDiskEncryption` (`state`/`ephemeral` LUKS2 with `nodeID`) | `bootstrap/installer/naslos-installer.yaml.tmpl` | Encrypts the Talos `STATE` and `EPHEMERAL` partitions (including `local-path` PVCs holding Authelia SQLite DB, `smtp.json`, `share-links.json`, audit trail, and node state) at rest on fresh installer-profile installs (`Naslos-Installer`) without requiring TPM2 or an external KMS. Dev VM bootstraps (`bootstrap/vm/naslos-vm.yaml`) and existing unencrypted nodes are not encrypted retroactively; existing nodes require a fresh install to adopt OS disk encryption. |
| Secret-file custody for Authelia JWT & Buddy KEK (`AUTHELIA_IDENTITY_VALIDATION_RESET_PASSWORD_JWT_SECRET_FILE`, `BUDDY_KEK_FILE`) | `charts/naslos/values.yaml`, `charts/naslos/templates/authelia-config.yaml`, `charts/naslos/templates/api-deployment.yaml` | Keeps the Authelia reset-password JWT secret out of `ConfigMap/authelia-config` and keeps the Buddy KEK out of `naslos-api`'s process environment (`/proc/1/environ`). |
| OpenLDAP `{ARGON2}` password hashing (`pw-argon2` via `slapd-contrib`) | `openldap/image/Dockerfile`, `openldap/image/entrypoint.sh` | Sets `olcPasswordHash: {ARGON2}` for new and rotated passwords (and reconciles existing directories on startup) while legacy `{SSHA}` accounts keep authenticating transparently. |
| `taints: $patch: delete` in `KubeNodeConfig` | `bootstrap/vm/naslos-vm.yaml` | Talos v1.15 default-applies `control-plane:NoSchedule` on a single-node cluster; with the taint, every workload without a toleration stays Pending. |
| No VIP on `eth0` (plain DHCP + reservation) | `bootstrap/vm/naslos-vm.yaml` | VIP == DHCP address fights kubelet node-IP selection (`no suitable node IP found`). |
| `UnattendedInstallConfig` strip after `gen config` | `Makefile` (`bootstrap-vm`) | v1.15 `gen config` emits a stock UIC doc that is mutually exclusive with `machine.install` — apply fails with "UnattendedInstallConfig config is incompatible with v1alpha1 config". `bootstrap-vm` pins `--kubernetes-version` from `scripts/build-install-pack.sh` so the generated config stays on v1.37.0 instead of 1.15's 1.38.0 default. |
| `pod-security.kubernetes.io/enforce=privileged` on `local-path-storage`, `naslos` **and** `naslos-privileged` | `scripts/deploy-vm.sh` | The local-path helper pod uses hostPath, and the API mounts hostPath volumes, so baseline PSA rejects them (`violates PodSecurity "baseline:latest": hostPath volumes`). The helper pod runs in the provisioner's namespace and the hostNetwork/privileged workloads live in `naslos-privileged`, so all three need the label. |
| `local-path` patched as default StorageClass | `scripts/deploy-vm.sh` | Chart PVCs don't set `storageClassName`; without a default class they never bind. |
| Helm ownership labels/annotations on the pre-created `naslos` namespace | `scripts/deploy-vm.sh`, `Makefile` (`--take-ownership`) | `helm --create-namespace` fails with "invalid ownership metadata" on an existing namespace; the namespaces and the old kubectl-created OpenLDAP Secrets are adopted into the release with `--take-ownership`. |
| Chart-generated OpenLDAP Secrets (lookup-guarded) | `charts/naslos/templates/openldap-secrets.yaml` | Previously `openldap/generate-secrets.sh` + standalone manifests outside Helm; the chart now generates them on first install and re-emits the existing bytes on upgrade so OpenLDAP is never re-keyed. |
| `---` between the OpenLDAP TLS and CA Secrets, plus a strict render load | `charts/naslos/templates/openldap-secrets.yaml`, `scripts/audit_yaml.py` | Without the separator, the CA Secret merged into the TLS Secret's document (last duplicate key wins), so a fresh install (0.7.1–0.7.89) never created `naslos-openldap-tls` and OpenLDAP, the API and the bootstrap hook hung on the mount. Every `helm template` load in `scripts/audit.sh` now rejects duplicate keys. |
| Talos admin `talosconfig` mounted into the API pod | `charts/naslos/templates/api-deployment.yaml` (`api.talosConfigSecret`) | The API resolves its endpoints from the talosconfig context; the chart does not set `TALOS_ENDPOINTS` (`TALOS_ENDPOINTS` is only an optional override). Without the mount, node management and metrics are disabled. |
| Agent degraded mode when ZFS is missing | `rust/agent/src/main.rs` + `rust/agent/src/server/` | The agent used to `log.Fatalf` without `/dev/zfs`; now it starts and ZFS endpoints return 503 instead of crash-looping. |
| No `olcTLSCipherSuite` in the slapd config LDIF | `openldap/image/entrypoint.sh` | Debian's OpenLDAP is built against GnuTLS, which rejects OpenSSL cipher strings (`HIGH:!aNULL:!MD5`) — `slapadd -n 0` fails on `cn=config` with an opaque error. |
| LDIF continuation lines with a single leading space | `openldap/image/entrypoint.sh` | Four-space continuations corrupt `olcAccess` values. |
| `--skip-crds` on Helm install | `Makefile` (`install`, `install-vm`) | Avoids CRD ownership conflicts with previously kubectl-applied CRDs. |

## Day-2 network changes (`FR-NET`)

The install path is deliberately DHCP with an auto hostname
(`bootstrap/vm/naslos-vm.yaml`,
`bootstrap/installer/naslos-installer.yaml.tmpl` and the installer wizard).
Static addressing, custom DNS and MTU are day-2 operations from
**Settings → Network** (`/settings/network`); they are not installer fields.

Use the page to:

- switch one physical link between DHCP and static addressing (1–4 CIDR
  addresses, optional gateway);
- set an MTU (576–9216; below 1280 needs an explicit confirmation);
- replace the resolver list or search domains, or return them to DHCP.

The install-time `hostDNS` setting is preserved by every resolver patch and the
UI shows it read-only. The hostname is read-only too: renaming the node breaks
the `kubernetes.io/hostname` node affinity on every local-path volume, so a
rename is not offered.

### Guard windows and re-pointing

A change runs `talosctl patch machineconfig --mode=try`. Talos applies it
immediately and reverts after 60 seconds unless another configuration update
lands. The API verifies the new state inside that window, confirms it with a
certSANs update, and then keeps a five-minute record so the operator can revert.
If the API pod restarts mid-change, the watchdog resumes or reverts the saved
record instead of leaving a pending change that blocks every later edit.

When an address changes, the browser loses the page and `https://<name>` only
works again once DNS (or `/etc/hosts`) points at the new address. Re-point it
from a machine still on the LAN; the Traefik hostPorts follow the node IP
automatically.

### Subnet and CNI caveats

- A static address outside the kubelet's current subnet is added to
  `KubeNodeConfig.nodeIP.validSubnets` in the same change. Without that the
  kubelet can pick the wrong node IP after the next restart.
- After an MTU change is confirmed the API rolls the Cilium DaemonSet, because
  the CNI detects the device MTU at agent start. Cilium's `devices: ""` means it
  auto-detects the interface.
- Resolver changes take effect through the host resolver (`hostDNS.enabled`), so
  no chart restart is needed.

### Recovering by hand

If the page is unreachable and the guard did not restore the node, follow
[operations.md → Network recovery](operations.md#network-recovery). The saved
snapshot lives in `NETWORK_STATE` (`/var/lib/naslos/network.json` on the state
PVC).

## The posture: Authelia + Traefik (`values-vm.yaml`)

This is the only posture. The instance is reachable exclusively through the
authenticating proxy; there is no NodePort, no `auth.disabled` and no other
unauthenticated listener:

```
https://naslos.local
  -> Traefik (hostPort 80/443 on the node)
     -> /authelia            -> Authelia portal (no forwardAuth)
     -> /api                 -> naslos-api   (forwardAuth + proxy-identity)
     -> everything else      -> naslos-ui    (forwardAuth)
```

- **Hostname** `naslos.local`: already resolvable through the mDNS record the
  Samba container advertises (`host-name=naslos`). Add a router/local-DNS A
  record `naslos.local -> <VM IP>` for clients without mDNS (Windows).
- **TLS**: the chart generates a self-signed certificate for the `domain` value
  on first install and reuses it across upgrades
  (`templates/tls-secret.yaml`, `lookup`-guarded). Import the `naslos-tls`
  Secret's `tls.crt` on a client to remove the browser warning, or point
  `ingress.tls.existingSecret` at a Secret from a real CA (keys `tls.crt` /
  `tls.key`).
- **2FA**: Authelia requires `two_factor` for `group:naslos_admins` on every path
  (users, groups, apps, volumes, datasets, disks, shares, pods, namespaces, ws,
  the owner buddy routes and the SPA itself). Enroll TOTP/WebAuthn at the first
  portal login.
- **No unauthenticated listener**: the UI NodePort and the `auth.disabled` /
  `AUTH_DISABLED` / `AGENT_AUTH_DISABLED` bypasses were removed. The API and the
  agent refuse to start without their credential.
- **Traefik dashboard**: `https://naslos.local/traefik/dashboard/`, linked from
  the sidebar for administrators only. The API is not exposed on any port
  (`api.insecure` off) and Authelia denies non-admin accounts on `/traefik`.

### Traefik RBAC (R-011)

The chart runs Traefik with `rbac.namespaced: true`, which replaces the
upstream ClusterRole/ClusterRoleBinding with a Role/RoleBinding in the release
namespace and in every namespace listed under
`providers.kubernetesCRD.namespaces`. The base values list the release
namespace plus the shared app namespaces (`naslos-apps`, `naslos-apps-priv`),
and the production/installer overlays list the same plus the fixed isolation
pool (`naslos-app-1..32`, `naslos-app-p1..p4`), so an app route or its copied
TLS Secret is readable where it is created. **The release namespace (`naslos`)
must stay in that list**: the upstream chart's
`providers.kubernetesCRD.namespaces` helper emits the value verbatim when it is
non-empty and does not prepend the release namespace (only the Role/RoleBinding
helper does), so omitting it leaves every platform IngressRoute unread —
Traefik answers a bare `404` for `/`, `/api/*`, `/authelia/*` and `/mcp` — even
though the Role exists. A compromised
Traefik pod can therefore read Secrets only in those platform namespaces, not
cluster-wide; the residual is that it can read *all* Secrets in them
(including the per-domain TLS copies and the app catalog credentials), because
`rbac.secretResourceNames` cannot express Traefik's per-domain TLS Secret names.
When you change `apps.isolation.namespaces` or `privilegedNamespaces`, update
the overlays' watched list in the same change. Keep
`apps.officialSource.credentialsSecret` empty on public catalogs, as the chart
does.

### First install / creating the operator

The chart does not seed a human account, and `/api/users` is an owner route, so
a bare `kubectl port-forward` POST now returns `401`: the request must carry the
`X-Naslos-Proxy-Secret` (Secret `naslos-proxy`) plus `Remote-User`/
`Remote-Groups`, from a source the API's NetworkPolicy allows. The working
options (an in-cluster curl from the Traefik/UI/`naslos-privileged` pods, or a
direct `ldapadd`) are in
[identity-sso.md](identity-sso.md#deployment--first-admin).

```bash
make install-vm VM_IP=<node-ip>
```

Verify, in order: `kubectl -n naslos get ingressroute` shows `naslos-ui`,
`naslos-api`, `naslos-authelia-portal` and `naslos-redirect`;
`kubectl -n naslos get svc` has **no** NodePort; `curl -sk
https://naslos.local/api/health` is 200; `curl -skI
https://naslos.local/api/users` redirects to `/authelia` (not 200); the browser
reaches `/authelia`, logs in, registers 2FA, and lands on the dashboard; the
Terminal page works (it proves `/api` goes straight to the API);
`http://<vm-ip>:30080` refuses.

### Recovery

There is no unauthenticated fallback. If the proxy or Authelia misbehaves, use
cluster access:

```bash
helm -n naslos rollback naslos          # previous release
# or, after a bad commit:
git revert <sha> && make install-vm VM_IP=<node-ip>
```

Pools, datasets and the state PVC (shares, buddy identity, notifications)
are untouched by a rollback, and `share-links.json` survives it (older builds
ignore it; links default off after upgrading again). The API exposes the
isolated share listener on Service port `8081` (`share`), always rendered but
off in node settings until an admin enables it. The `shareLinks` node-settings
section itself does **not** survive a schema rollback: v9 adds `ai.datasets[]`
(per-dataset indexing settings/consent), so rolling back from v9 to an N-1 v8
build requires restoring the pre-migrate `node-settings.json` backup (or
removing `ai.datasets` and setting `version: 8`); rolling back from v8 to v7
remove `shareLinks` and set `version: 7`. Do this before the older API starts —
see
[operations.md](operations.md#share-links-and-node-settings-schema-rollback).
`.naslos/index/` is ignored by older builds and rebuilt from files on
upgrade.

**Operator locked out (lost the TOTP device, Authelia DB corruption, portal
loop).** In order, least destructive first:

1. **Another factor still works?** Log in with a registered WebAuthn device, or
   the recovery/one-time codes if they were saved. The elevated-session one-time
   code is written to the Authelia volume and can be read with
   `kubectl -n naslos exec statefulset/naslos-authelia -- cat /config/notification.txt`.
2. **Session/identity checks.** Confirm the Authelia pod is running and can bind
   LDAP: its logs show `LDAP Result Code 49` when the bind password and the
   `naslos-openldap` Secret's `service-password` disagree. Fix by aligning the
   Secret (never by committing a literal).
3. **Reset the second factor.** The password and both factors are recoverable
   from the installer recovery ZIP or a `talosconfig` without manual SQL edits:
   see [operations.md](operations.md#account-recovery-administrator-lockout)
   for the exact commands (`authelia storage user totp delete`,
   `authelia storage user webauthn delete`, and the audited admin password
   reset). Only if that path is unavailable, scale Authelia down
   (`kubectl -n naslos scale statefulset/naslos-authelia --replicas=0`) and
   either restore `/config/db.sqlite3` from a backup on the PVC, or delete the
   affected rows in `totp_devices` / `webauthn_devices` with `sqlite3` in a
   throwaway pod that mounts the same PVC. Scale back up and enrol again at
   first login.
4. **Last resort: `helm -n naslos rollback naslos`** (or `git revert` + `make
   install-vm`). The Authelia PVC, pools and the shares/buddy/notifications PVCs
   are not part of the rollback, so nothing is lost; the proxy posture is simply
   restored to the last working revision.

Never re-introduce a bypass to recover: the removed NodePort / `AUTH_DISABLED`
paths are gone for a reason, and cluster access is always available.

### Running the E2E suite

The Playwright suite authenticates like a person: a `setup` project logs into the
Authelia portal once (password + a TOTP generated from the shared secret) and
every test reuses that session through `storageState`. Credentials are
mandatory; a target that does not challenge is an error, not a fallback.

```bash
cd ui
# credentials, once (never committed - ui/.env.playwright.local is gitignored)
printf 'NASLOS_ADMIN_USER=admin\nNASLOS_ADMIN_PASSWORD=%s\nNASLOS_TOTP_SECRET=%s\n' \
  '<password>' '<base32 secret>' > .env.playwright.local
chmod 600 .env.playwright.local

PLAYWRIGHT_BASE_URL=https://naslos.local ./node_modules/.bin/playwright test
```

- `NASLOS_TOTP_SECRET` is the base32 secret behind the enrolment QR; without it
  the suite cannot authenticate. `NASLOS_TOTP_CODE` works for a single run only.
  Authelia refuses a code it has already accepted, so a second run inside the
  same 30 s window waits for the next one and retries.
- The file browser, share-link, model-connection, dataset-indexing and
  search/Ask specs are fully mocked and run in the `mocked` project against a
  local preview (`cd ui && npm run test:mocked`); they skip if that preview is
  not running, so a bare live `playwright test` does not exercise them.
  `scripts/audit.sh`/CI currently do not run `test:mocked`; treat it as a
  required manual/CI gate for UI changes and the 1.0 candidate checklist (see
  [1.0.0-candidate.md](1.0.0-candidate.md)).
- The two self-send tests target the in-cluster API
  (`http://naslos-api.naslos.svc.cluster.local:8080`) by default, because the
  API pod cannot resolve `naslos.local` (mDNS is not in cluster DNS).
  `NASLOS_RECEIVER_URL` overrides it; `NASLOS_RECEIVER_URL=origin` targets the
  browser origin instead, for a network with a real DNS record for the
  appliance.
- The suite **mutates the live instance**: it creates and deletes users, groups,
  shares and datasets, writes and removes buddy schedules, and performs real
  self-sends. Run it on a maintenance window, not on a system you cannot afford
  to see churned.
- The interactive terminal tests run here: `/api` goes straight from Traefik to
  the API, so the authenticated session reaches it.

## Helm values walkthrough (`charts/naslos/values.yaml`)

| Key | Default | Notes |
| --- | --- | --- |
| `api.*` | enabled, 1 replica, port 8080 | ClusterIP service |
| `ui.*` | enabled, 1 replica, port 80 | ClusterIP service |
| `agent.*` | privileged, host mounts | DaemonSet per node; `agent.smartctl.*` bundles the static SMART reader and mounts `/sys` read-only |
| `files.*` | enabled, image `ghcr.io/aessemops/naslos-files`, TLS on, token generated; `files.extractor.resources` defaults (50m/64Mi requests, 500m/512Mi limits) | file broker in `naslos-privileged` (FR-FILE A1/A2/A3, FR-LINK B1, FR-RAG C2): pod-network Service :9092, `/var/mnt` RW HostToContainer, read-only rootfs, min caps incl. `LINUX_IMMUTABLE`, token/TLS secrets + workload copy `naslos-files-ldap` (LDAP password+CA), ingress from API only, no Internet egress and excluded from shared workload egress; the same image runs the unprivileged **extractor sidecar** (`--extract-server`, no data mounts, non-root uid 65532, dropped ALL caps, read-only rootfs, shared socket/scratch emptyDir only) with Tesseract + 9 OCR language packs and Poppler; see [files.md](files.md) and [search.md](search.md) |
| share links | no Helm toggle (API-owned node settings, off by default) | `naslos-api` container/Service port `8081` (`SHARE_LINKS_LISTEN`, `SHARE_LINKS_PORT`, `SHARE_LINKS_API_SERVICE`), `SHARE_LINKS_CONFIG=/var/lib/naslos/share-links.json` on the state PVC; chart renders the LAN/NetBird `/s` route with `ipAllowList` + share security/identity strip; public `share.<domain>` route + CNAME rendered at runtime in `naslos-apps` when an admin enables `shareLinks.publicReach`; see [files.md](files.md#share-links-b1-fr-link) |
| `diskHealth.*` | enabled, 55 °C, 80 % | per-disk SMART/ZFS notification thresholds |
| `shares.*` | SMB/NFS on, AFP off | see [shares.md](shares.md) |
| `traefik.*` | web :80, websecure :443 | LoadBalancer service, dashboard API on with `basePath: /traefik`; `values-vm` adds `ports.*.hostPort` |
| `authelia.*` | domain `naslos.local` | config map; LDAP backend in template; portal at `/authelia` when ingress is on; `authelia.pod.initContainers` includes the bounded `wait-for-ldap` guard (gotcha #16) |
| `ingress.*` | disabled | Traefik IngressRoutes + middlewares; `ingress.tls` (secretName/existingSecret) |
| `auth.*` | generated shared secret | owner-route gate (NAS-001); no `disabled` switch exists |
| `ntfy.server.url` | empty ⇒ public `ntfy.sh` | no bundled ntfy chart; see [notifications.md](notifications.md) |
| `storage.*` | localPath only | see [storage-zfs.md](storage-zfs.md) |
| `openldap.*` | bind DN + image | the bind/admin passwords are generated by the chart into the `naslos-openldap` Secret (lookup-guarded, preserved across upgrades); nothing is committed |
| `workloadNamespace` | `naslos-privileged` | namespace for the hostNetwork/privileged workloads (AUDIT-M6) |
| `global.naslosOpenldapHost` | `naslos-openldap` | OpenLDAP Service name the parent chart passes to the vendored subcharts (the Authelia `wait-for-ldap` init container reads it); keep it equal to `openldap.serviceName` |
| `cloud.*` | state files + 60 s tick + fullEvery 30 | cloud backup stores; rendered unconditionally ([cloud-backup.md](cloud-backup.md)) |
| `networkPolicy.cloudEgress` | `true` | dedicated API egress: public HTTPS:443 (`cloudEgressCIDRs`, default `0.0.0.0/0`) plus each `cloudPrivateEndpoints` `{cidr, port}` |
| `naslos-api-ai-egress` (always rendered) | no toggle | model connections: TCP 443 to public addresses plus `networkPolicy.nodeCIDR` and the Naslos app namespaces for the own-server private opt-in. No AI-specific Helm value exists; the API resolver re-checks loopback/metadata/node IP/cluster at connect time and revalidates redirects (FR-RAG-03, see [search.md](search.md)) |
| `networkPolicy.cloudPrivateEndpoints` | `[]` | RFC1918 S3/MinIO endpoints; also feeds `CLOUD_PRIVATE_CIDRS`. Plaintext needs the destination's `allowInsecureHttp` acknowledgement |
| `networkPolicy.podCIDR` | `10.244.0.0/16` | always blocked as a cloud endpoint (with `serviceCIDR` and the node IP) |
| `networkPolicy.netbirdCIDR` | `100.64.0.0/10` | NetBird overlay CIDR(s) admitted to Traefik and the `nas.<domain>`/raw-IP dashboard allowlist (RFC 6598 CGNAT, not public). `nodeCIDR`, `ingressPluginsCIDR`, `publicIngressCIDR`, `nfsClientCIDR`, `apps.localOnlyCIDR` and `netbirdCIDR` accept a scalar or a list (FR-NB-10) |
| `namespace` | (removed) | every template uses `.Release.Namespace`, so `helm -n <ns>` decides it (AUDIT-L9) |

## ZFS ARC

> **Not capped, and not planned (2026-10-24).** The runtime knob works
> (`echo <bytes> > /sys/module/zfs/parameters/zfs_arc_max` drops `c_max`
> immediately, verified live), but no boot-persistent Talos route reaches it on
> this platform:
>
> - `machine.kernel.modules[].parameters: [zfs_arc_max=<bytes>]` is ignored: the
>   `siderolabs/zfs` extension loads the module itself, so Talos never passes the
>   parameter (`zfs_arc_max` stayed `0` across two reboots on Talos v1.14.1).
> - `machine.install.extraKernelArgs` is unsupported with SDBoot.
> - A `machine.files` `/etc/modprobe.d/zfs.conf` drop-in was ignored too and
>   coincided with a CRI boot failure (reverted).
>
> A privileged agent initContainer could write the host sysfs value on every
> boot, but that trade-off was rejected, so the item is closed. The default
> `c_max` is ~80 % of RAM (~4.76 GiB of the 5.76 GiB node). `zfs.arcMax` is not
> in the chart because nothing consumed it.

## Secrets to rotate before production

- LDAP credentials live only in the chart-generated `naslos-openldap` Secret
  (`admin-password`, `service-password`) and are no longer in values
  (AUDIT-H1 fixed). To rotate the service password: patch the Secret, then
  re-run the bootstrap Job (delete the completed
  `job/naslos-openldap-bootstrap` and re-run `make install-vm`; it is a
  post-install/post-upgrade hook, so the upgrade recreates it) so the directory
  entry gets the new SSHA, then the pods roll.
- The OpenLDAP **admin** password is generated randomly by the chart on first
  install (NAS-010, closed). To choose it explicitly set `openldap.adminPassword`
  for one install, or patch the Secret afterwards; the StatefulSet's initial
  database bootstrap uses the Secret value at first boot.
- `authelia-config` `jwt_secret` (generated once into the `naslos-authelia-jwt`
  Secret since 2026-09-19, so it survives upgrades; rotate if it shows up in
  git/diffs)
- Internal CA (`naslos-openldap-tls` secret) — replace with a real CA if you
  want browser-trusted HTTPS.
- `naslos-tls` (the ingress certificate) is chart-generated and self-signed for
  the `domain` value; trust it per client, or set `ingress.tls.existingSecret`
  to a real certificate. To force renewal, delete the Secret and re-run the
  upgrade.

## Upgrades

- **Helm**: `make install` re-runs `helm upgrade --install`, applying new chart
  values and templates.
- **Talos**: `talosctl upgrade`; the ZFS and NetBird extensions come from the schematic
  (see [bootstrap.md](bootstrap.md#upgrades)).
- **Images**: bump `*.image.tag` in `values.yaml` and re-run `make install`.

## Desktop installer (install pack)

The desktop installer (`Naslos-Installer`, a separate repo) provisions a
freshly-booted Talos node end to end. Naslos-Linux only supplies the pack and
the stable interfaces ([installer-contract.md](installer-contract.md); spec
`FR-INSTALL`):

```bash
make install-pack            # dist/naslos-install-pack-0.10.0.tar.gz (+ .sha256)
```

The pack bundles the umbrella chart (with vendored subcharts),
`values-installer.yaml`, the parameterised machine-config template, Cilium, the
pinned local-path manifest and the schematic, plus a `metadata.json` that pins
`talosVersion`, `schematicId`, the amd64 ISO URL and a sha256 per member. The
`release` GitHub Actions workflow attaches it, and the checksum file, to a
semantic `vX.Y.Z` release, then dispatches `AessemOps/Naslos-Installer` so the
installer rebuilds against it. The installer resolves the **newest `vX.Y.Z`
tag** (it ignores non-semver tags such as `latest`) and derives its Talos /
schematic gate from the pack's `metadata.json`.

A **released** pack also pins each chart image by digest to
`ghcr.io/aessemops/naslos-*` (FR-INSTALL-13): the tag workflow publishes the
images first, then `scripts/pin-installer-values.py` rewrites the packed
`values-installer.yaml` and `metadata.json.images` records the exact
references. A digest wins over a tag (VER-2), and the pack build fails closed if
any of the 9 chart images is missing from the digest map. A local
`make install-pack` has no digest map and keeps the tag placeholders. See
"GHCR images + release tags" above.

`values-installer.yaml` is the installer profile: it parameterises the image
repository base and **must not** reference the private VM registry. The engine
overrides `domain`, `sso.domains`, `shares.discovery.name`, `openldap.host` and
the three LAN `networkPolicy` CIDRs (`nodeCIDR`, `ingressPluginsCIDR`,
`nfsClientCIDR`) at install time; it must **not** override a digest-pinned image
reference. `networkPolicy.publicIngressCIDR` comes from the packed
`values-installer.yaml` (`0.0.0.0/0`) to allow public app domains through
Traefik. The CIDR override keys accept a single CIDR string (installer
default) or a list of CIDRs; the chart's `networkPolicy.netbirdCIDR`
(default `100.64.0.0/10`) is pack-owned and is not an installer override.
The bootstrap patches also pin etcd `advertisedSubnets`/`listenSubnets` on an
`EtcdMemberConfig` document (FR-NB-12) so the NetBird `wt0` address is never
advertised by the control plane.

The installer creates **no** ZFS pool: after first login the `/setup` wizard
plans or imports storage through the guided setup API (see
[user-guide.md](user-guide.md#getting-started)). NetBird remote access is
likewise API-owned after install: the pack only ships the extension in the
schematic, `PUT /api/remote-access/netbird` manages `remoteAccess` node
settings, and the one-off setup key exists only in the
`naslos-netbird-setup` Secret in `naslos-keys` until enrolment purges it
(FR-NB-02/05). There is no installer override for remote access.

## Uninstall

```bash
make uninstall
# NOTE: this does NOT delete ZFS pools or PVCs. Clean those up explicitly.
```