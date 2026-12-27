# GPU support (design spike)

**Status:** design spike, 2026-11-29. **No code exists.** There is no schematic
change, no chart object, no API route, no UI surface and no test in this tree.
This document is the design that a follow-up implementation plan builds on. It
is written against Talos `v1.14.8` / Kubernetes `v1.37.0`, the versions the
install pack pins (`docs/installer-contract.md` §1).

Scope agreed with the owner:

1. **App hardware transcoding** — Intel/AMD via VAAPI/QSV (`/dev/dri`) and
   NVIDIA via NVENC. This is the release-target feature.
2. **VM PCIe passthrough** (`FR-VMT-15`) — described as a **later phase**. It
   shares the discovery and security work but is a different, heavier data path.

Every proposed requirement id in §11 is a **proposal** and is marked `[OPEN]`.
`docs/spec.md` is deliberately **not** edited by this spike.

> Placeholders: `<naslos-host>` stands for the UI authority and `<node>` for the
> node address. Real values stay in the private handoff, per AGENTS.md.

---

## 1. Decision summary

| Question | Answer for this design |
| --- | --- |
| Does the node have a usable GPU? | **Unknown.** No hardware inventory exists in the repo or the handoff. §2 is the mandatory first step and it gates every choice below. |
| Can app transcoding ship without a Talos change? | **No.** Both vendor paths need kernel modules and firmware that stock Talos does not ship (`CONFIG_DRM_I915=m`, `CONFIG_DRM_AMDGPU=m` in the Talos kernel package, with the `.ko` files only copied back by the vendor extension). Every path changes the Image Factory schematic id. |
| Device plugin or `hostPath /dev/dri`? | **Device plugin**, because PSA `baseline` forbids `spec.volumes[*].hostPath` outright. `hostPath` remains a documented fallback for the privileged app pool only. |
| One plugin or several? | Intel: `intel-device-plugins-for-kubernetes` GPU plugin. AMD (and any `/dev/dri` the Intel plugin does not cover): `squat/generic-device-plugin`. NVIDIA: `NVIDIA/k8s-device-plugin` with a `nvidia` RuntimeClass. All three are chart-owned DaemonSets, never catalog charts. |
| Who validates the GPU request? | The API. GPU capability and count are **platform-injected** Helm values, the same way `datasets` and `persistence.storageClass` already are — the catalog schema whitelist strips platform-sensitive keys, so a chart must never be handed a raw device path. |
| Does this need an installer release? | **Yes, exactly-coupled.** The schematic id changes, so `docs/installer-contract.md`, `metadata.json`, `ExpectedSchematicID`, and a Naslos-Installer build at the **same** `vX.Y.Z` move together (AGENTS.md cross-repo rule). |
| Does an existing node need downtime? | **Yes, one reboot**: `talosctl upgrade` to the new schematic (or the web upgrader's `talos` operation). |
| VM passthrough in this release? | **No.** Phase 4. It also contends for the same physical device: a GPU is either a container device or a `vfio-pci` guest device, never both at once. |

**Recommendation:** implement Phase 1–3 (Intel/AMD `renderD128` first, because it
is the cheapest and most common NAS case, then NVIDIA), and treat FR-VMT-15 as
its own release with its own security review.

---

## 2. Step 0 — discover the hardware (blocking)

Nothing in this repo records the node's PCI inventory. `talosctl` is the only
inventory tool (no shell, no `lspci`). Run these before choosing a vendor path:

```bash
export TALOSCONFIG=bootstrap/vm/talosconfig        # historical path; points at the node

# Full PCI inventory: class/vendor/product/driver/IOMMU group
talosctl -n <node> get pcidevices -o yaml

# DMI identity (board/CPU family) and CPU features (VT-d / AMD-Vi)
talosctl -n <node> get systeminformation -o yaml
talosctl -n <node> get processors -o yaml

# What the kernel did with graphics devices
talosctl -n <node> dmesg | grep -iE 'i915|xe |amdgpu|nvidia|drm|nouveau'

# Present device nodes and DRM driver binding
talosctl -n <node> read /sys/class/drm/card0/device/uevent
talosctl -n <node> read /sys/class/drm/renderD128/device/uevent

# Extensions already installed (empty today apart from zfs)
talosctl -n <node> get extensions
# Extension-derived node labels, from the kubeconfig the operator already has
kubectl get node <node-name> --show-labels

# Only meaningful if an NVIDIA card is present
talosctl -n <node> read /proc/driver/nvidia/version

# Needed later for passthrough, not for transcoding
talosctl -n <node> read /proc/cmdline            # iommu=pt / amd_iommu=on
talosctl -n <node> dmesg | grep -i iommu
```

What each outcome implies:

| Finding | Consequence |
| --- | --- |
| Intel iGPU, `i915`-era (Skylake .. Alder Lake) | Best case. `siderolabs/i915`, QSV/VAAPI with `renderD128`. No discrete-GPU prerequisites. (Microcode comes from the CPU row in §3.1, not from the GPU branch.) |
| Intel Arc **discrete** (Alchemist/DG2, Battlemage) | `xe` KMD for Battlemage and `i915` for Alchemist-generation parts; Arc discrete additionally wants `siderolabs/mei`. Userspace driver in the app image must match the host KMD (`i915` vs `xe`), so the chart default device string matters. |
| Intel **integrated** Xe2 (Lunar Lake) | `xe` KMD, **no `mei`** — only the discrete Arc boards need MEI. Same KMD/UMD matching rule as above. Meteor Lake shipped on `i915` and gained `xe` later, so let the discovery step report the bound KMD rather than inferring it from the generation. |
| AMD (RDNA/RDNA2+) | `siderolabs/amdgpu`; VAAPI only (no AMD QSV); weaker tone-mapping support than Intel. Microcode is selected by the CPU vendor (§3.1), independently of the GPU. |
| NVIDIA consumer (GeForce/RTX) | `nvidia-open-gpu-kernel-modules-<track>` + `nvidia-container-toolkit-<track>`, `nvidia.com/gpu`, NVENC subject to the consumer session cap (see §10, R5). |
| NVIDIA datacenter (NVLink, A/H series) | Same extensions plus `nvidia-fabricmanager-<track>` at the matching driver version; not expected on a NAS appliance. |
| No GPU / non-GPU BMC video | Feature degrades to "unavailable" everywhere (§9). Do not add extensions. |
| Two GPUs of different vendors | Supported by design (one resource name each), but sharing policy and the `renderD128`/`renderD129` ordering trap apply (§4.4, §10 R7; discovery in §5.1). |

**Do not** choose the schematic before this inventory exists: adding `i915` to
the image changes the schematic id for every node in the fleet even if the
hardware is AMD.

---

## 3. Talos layer

### 3.1 Required system extensions

All of these are official Sidero-maintained extensions, pinned per Talos release
by the Image Factory. Every row is `core` **except `siderolabs/zfs`, which is
`extra`** — the tier is recorded per row in the table below.

| Extension | Tier | Provides | Needed for |
| --- | --- | --- | --- |
| `siderolabs/i915` | core | `i915.ko` + `/usr/lib/firmware/i915` | Intel GPUs on the upstream `i915` KMD (older client parts) |
| `siderolabs/xe` | core | `xe.ko` + Intel GPU firmware | Intel `xe`-KMD parts (Lunar Lake iGPU, Battlemage discrete) |
| `siderolabs/mei` | core | MEI kernel modules | Intel **discrete** Arc on either KMD (Alchemist, Battlemage); never the iGPU |
| `siderolabs/intel-ucode` | core | Intel microcode | All Intel CPUs (also a security fix stream) |
| `siderolabs/amdgpu` | core | `amdgpu.ko`, `amdxcp.ko` + `/usr/lib/firmware/amdgpu` | AMD GPUs |
| `siderolabs/amd-ucode` | core | AMD microcode | All AMD CPUs |
| `siderolabs/nvidia-open-gpu-kernel-modules-<track>` | core | OSS `nvidia*.ko` (dual MIT/GPLv2) | NVIDIA (default choice) |
| `siderolabs/nonfree-kmod-nvidia-<track>` | core | proprietary `nvidia*.ko` | NVIDIA hardware that the OSS modules do not support |
| `siderolabs/nvidia-container-toolkit-<track>` | core | NVIDIA userspace libs + `nvidia-persistenced` service | NVIDIA runtime path |
| `siderolabs/nvidia-fabricmanager-<track>` | core | Fabric Manager | NVLink datacenter cards only |
| `siderolabs/zfs` | extra | ZFS | already in the schematic |

`<track>` is a branch, not a version ordering: `production` and `lts` are
**parallel** long-lived branches (and `new-feature` exists only on some Talos
lines). The three NVIDIA families also use different reference forms, so the
full v1.14.8 pin is:

| Extension family | Reference form | v1.14.8 (`production`) | v1.14.8 (`lts`) |
| --- | --- | --- | --- |
| `nvidia-open-gpu-kernel-modules-<track>` / `nonfree-kmod-nvidia-<track>` | `<driver>-<talos-release>` | `595.112.07-v1.14.8` | `580.196.07-v1.14.8` |
| `nvidia-container-toolkit-<track>` | `<driver>-v<toolkit-version>` | `595.112.07-v1.19.1` | `580.196.07-v1.19.1` |
| `nvidia-fabricmanager-<track>` | `<driver>` | `595.112.07` | `580.196.07` |

There is **no `new-feature` track on v1.14.8** — the `nvidia-*-new-feature`
extensions exist on `main`/v1.15 only, so an example lifted from `main` would
name an extension the v1.14.8 schematic cannot install. Source:
`https://factory.talos.dev/version/v1.14.8/extensions/official` (the same
listing `talosctl image factory schematic render` resolves against). Note that
`lts` here (580.x) is **older** than `production` (595.x); pick the branch the
hardware needs, do not read it as "newest".

**The kernel-module and toolkit extensions must be the same driver version and
the same track.** Mixing tracks or driver versions across the three families is
the most common "GPU present, `nvidia-smi` works, NVENC fails" failure.

Notes that matter for the design:

- The extensions only copy modules and firmware (`drm/i915/pkg.yaml` copies
  `files/modules.txt` entries and `/usr/lib/firmware/i915`); the **kernel
  package already builds them as modules** (`CONFIG_DRM_I915=m`,
  `CONFIG_DRM_AMDGPU=m`), which is why no custom kernel is needed.
- Extensions are activated **only at install or upgrade**. There is no runtime
  `modprobe` equivalent.
- Microcode extensions are security-relevant (Spectre-class fixes) and must move
  with the Talos version, not be pinned independently.

### 3.2 The schematic changes, and that changes the schematic id

`bootstrap/schematic/naslos.yaml` is the single source of the OS image. Adding
extensions changes the file, and the Image Factory id is a hash of its
contents, so **the id changes**. The current id
(`e9b08940bd0f10cfa3737d241ae24887f63a018a0ec11a13319c0a806b510c21`) is pinned by
name in six files besides the schematic that produces it:

| File | What is pinned |
| --- | --- |
| `bootstrap/schematic/naslos.yaml` | the extension list itself (the id derives from it) |
| `bootstrap/installer/naslos-installer.yaml.tmpl` | `machine.install.image` |
| `bootstrap/vm/naslos-vm.yaml` | `machine.install.image` |
| `charts/naslos/values-vm.yaml` | `release.schematicId` |
| `scripts/build-install-pack.sh` | `SCHEMATIC_ID` + no-op gate |
| `docs/bootstrap.md` | the documented ISO/installer URLs |
| `docs/installer-contract.md` | `metadata.json` example and §6 ISO block |

Proposed schematic shape (documented here only; not applied). The block below
shows the **Intel integrated variant** — it is what §2 should produce only after
`talosctl get pcidevices` confirms an Intel GPU. `zfs` and `netbird` are
unconditional today (netbird is inert until configured).

Two independent choices, and keeping them separate matters: **microcode follows
the CPU vendor, the GPU block follows the GPU vendor.** They can differ — an
AMD CPU with an NVIDIA card gets `amd-ucode` and no Intel microcode:

```yaml
customization:
  systemExtensions:
    officialExtensions:
      - siderolabs/zfs
      - siderolabs/netbird   # non-GPU; inert until an ExtensionServiceConfig exists
      # 1. Microcode: from the CPU vendor in `talosctl get processors`.
      # - siderolabs/intel-ucode       # Intel CPU
      # - siderolabs/amd-ucode         # AMD CPU
      # 2. GPU stack: uncomment the block §2 selects, and nothing else.
      # --- Intel i915-era (Skylake..Alder Lake iGPU, Alchemist/DG2 discrete) ---
      # - siderolabs/i915
      # - siderolabs/mei                # discrete Arc (Alchemist) only, not the iGPU
      # --- Intel xe-era (Lunar Lake iGPU, Battlemage discrete) ---
      # - siderolabs/xe
      # - siderolabs/mei                # discrete Arc (Battlemage) only, not the iGPU
      # --- AMD GPU ---
      # - siderolabs/amdgpu
      # --- NVIDIA (v1.14.8 has production + lts, no new-feature) ---
      # - siderolabs/nvidia-open-gpu-kernel-modules-production
      # - siderolabs/nvidia-container-toolkit-production
```

Two viable variants, and the choice is an owner decision:

- **Variant A (recommended): one schematic carrying, at most, one vendor's GPU
  stack.** A single-node appliance installs from one image; adding a vendor is
  a release-level decision, not a per-node option. Keeps the installer contract
  a single `schematicId`.
- **Variant B: several schematics (`naslos`, `naslos-intel`, `naslos-nvidia`,
  …).** The install pack's `metadata.json` would need a schematic **map**, the
  installer a picker, and `ExpectedSchematicID` a set. This is a bigger
  contract change and multiplies release QA. Not recommended for v1.

Do **not** put both NVIDIA and Intel stacks in one image "just in case": it
inflates the image, pulls two driver trees into the initramfs, and every NVIDIA
track bump then forces an Intel node to reboot too.

### 3.3 Kernel module loading

Talos v1.14 deprecates `.machine.kernel.modules` in favour of one
`KernelModuleConfig` document per module, and the installer template still uses
the legacy block for `zfs`. The GPU work should use the **new** documents so it
does not pile onto a deprecated field:

```yaml
apiVersion: v1alpha1
kind: KernelModuleConfig
name: nvidia
---
apiVersion: v1alpha1
kind: KernelModuleConfig
name: nvidia_uvm
---
apiVersion: v1alpha1
kind: KernelModuleConfig
name: nvidia_drm
---
apiVersion: v1alpha1
kind: KernelModuleConfig
name: nvidia_modeset
```

Semantics that constrain the design:

- Talos loads modules added to the config, **never unloads** them, and applies
  module parameters only on first load. Removing a module or changing its
  parameters therefore needs a reboot.
- `i915`/`amdgpu` are normally auto-loaded by udev when the PCI device probes;
  an explicit document is still required for the NVIDIA stack because nothing
  in userspace `modprobe`s it.
- Module loading is a machine-config change, so it lands through the same
  template/overlay path as everything else (`bootstrap/installer/…tmpl`,
  `bootstrap/vm/naslos-vm.yaml`) — not a one-off `kubectl`/`talosctl patch`
  (AGENTS "Every fix must be in a fresh install").
- The NVIDIA path on `release-1.14` additionally needs
  `net.core.bpf_jit_harden=1` via a `SysctlConfig` document (see §6.2). It is a
  relaxation of a KSPP default and is therefore **NVIDIA-only**, never part of
  the base schematic.

### 3.4 NVIDIA runtime: RuntimeClass, not a default runtime

Containerd on Talos 1.14 (`containerd 2.3.4`) is configured through
`CRICustomizationConfig` documents; `/etc/cri/conf.d/20-customization.part` is
the deprecated but supported equivalent.

The design decision: **register the NVIDIA handler, do not make it the default
runtime.** The node also runs the API, UI, Authelia, Traefik and the agent; a
`default_runtime_name = "nvidia"` puts every pod through the NVIDIA runtime and
is exactly the kind of global change that breaks unrelated workloads.

```yaml
apiVersion: v1alpha1
kind: CRICustomizationConfig
name: nvidia-runtime
content: |
  [plugins."io.containerd.cri.v1.runtime".containerd.runtimes.nvidia]
    runtime_type = "io.containerd.runc.v2"
    [plugins."io.containerd.cri.v1.runtime".containerd.runtimes.nvidia.options]
      BinaryName = "/usr/bin/nvidia-container-runtime"
```

```yaml
apiVersion: node.k8s.io/v1
kind: RuntimeClass
metadata:
  name: nvidia
handler: nvidia
```

This is **version-bound and branch-specific**. On the `release-1.14` branch the
`nvidia-container-toolkit` extension ships the userspace libraries, the
`nvidia-persistenced` service and a `nvidia-container-runtime` package (built
from the `nvidia-container-toolkit` sources), so the RuntimeClass above works
and the v1.14 guide says to disable both the driver and toolkit components of
the GPU Operator. Upstream `main`/v1.15 moved the other way: the extension
"no longer includes the NVIDIA Container Toolkit", the GPU Operator installs it
under `/var/lib/nvidia`, registers it through NRI, and pods get CDI with no
RuntimeClass. A Talos bump therefore changes this section's answer, and the
schematic must re-read it rather than assume `nvidia-container-runtime` exists.

Charts that need NVENC then set `runtimeClassName: nvidia` (or the platform
injects it, §5.3). If a future release wants CDI instead of the runtime shim,
it also needs `cdi_spec_dirs` pointing at a **writable** path (`/var/cdi/...`),
because `/etc` is read-only on Talos — record that as an open question, not a
default.

### 3.5 Delivery: schematic change ⇒ installer release, or nothing

Because the schematic id is part of the install pack contract:

1. `bootstrap/schematic/naslos.yaml` changes → new schematic id.
2. `scripts/build-install-pack.sh` must be updated and its
   `expected_installer != published_installer` gate is what proves the template
   and the id still agree.
3. `metadata.json.talosVersion` / `schematicId` change, so the installer's
   `ExpectedTalosVersion`/`ExpectedSchematicID` gate rejects the pack until the
   **Naslos-Installer** repo is rebuilt at the **same** `vX.Y.Z` (AGENTS
   cross-repo rule; `docs/installer-contract.md` §1).
4. `docs/installer-contract.md` and `docs/bootstrap.md` must show the new id and
   URLs in the same change.
5. Existing installer-profile nodes get the new image through the existing
   **Talos** operation (`factory.talos.dev/installer/<schematic>:<version>`,
   `FR-UPD-05/§7.5`), which already snapshots etcd and reboots. A
   `make install-vm` node has no `release` block and needs a manual
   `talosctl upgrade --image …`; document that as an explicit install gap.

This is the single largest process risk in the feature: a GPU enablement is
**not** a chart-only change. See §10 R1.

---

## 4. Kubernetes exposure

### 4.1 `hostPath /dev/dri` is not an option in baseline namespaces

PSA `baseline` — enforced on `naslos-app-1..32` and on the shared
`naslos-apps` — states *"HostPath volumes must be forbidden"*
(`spec.volumes[*].hostPath` must be undefined). A pod that mounts
`/dev/dri` from the host is rejected at admission.

A **device plugin** is compatible with `baseline`: the pod spec only carries an
integer in `resources.limits`, and the container runtime injects the device
node. No volume, no privileged container, no added capability.

The one place `hostPath` still works is the privileged app pool
(`naslos-app-p1..4`, PSA `privileged`) — and the repo already uses that pattern
for dataset access. Design rule:

| Namespace tier | GPU access |
| --- | --- |
| `naslos-apps`, `naslos-app-N` (baseline) | device plugin resource only |
| `naslos-apps-priv`, `naslos-app-pN` (privileged) | device plugin **or** `hostPath /dev/dri` (explicit opt-in, second confirmation like `privilegedConfirmed`) |

The privileged fallback exists because some third-party charts hard-code a
`/dev/dri` mount and cannot be templated; it must be a documented, warned
choice, not the default.

### 4.2 Device plugin choices

| Vendor | Plugin | Advertised resource | Notes |
| --- | --- | --- | --- |
| Intel | `intel-device-plugins-for-kubernetes` GPU plugin | `gpu.intel.com/i915`, `gpu.intel.com/xe`, `gpu.intel.com/monitoring` | Privileged DaemonSet mounting `/dev`, the kubelet device-plugin socket and `/var/run/cdi`; the base manifest selects `kubernetes.io/arch: amd64` and the `nfd_labeled_nodes` overlay narrows it to NFD-labelled nodes, so NFD is optional. `-shared-dev-num`, `-allocation-policy`, `-bypath` knobs. |
| AMD (and generic `/dev/dri`) | `squat/generic-device-plugin` | `devic.es/<name>` (its default domain changed from `squat.ai`; pin the flag) | One `--device` document exposing the render node(s); `count:` controls how many pods may share. No vendor awareness, no KMD/UMD matching. |
| NVIDIA | `NVIDIA/k8s-device-plugin` | `nvidia.com/gpu` | Requires the `nvidia` RuntimeClass (`runtimeClassName`) or CDI; supports time-slicing and MPS for sharing; exposes all GPUs unless a count is requested. |

All three are **platform** workloads: they belong in `naslos-privileged` (a
namespace the chart already marks PSA `privileged`), gated behind a chart value
(`gpu.enabled` / `gpu.vendor`), because:
- they need `hostPath` for `/var/lib/kubelet/device-plugins` and `/dev`, which no
  baseline app namespace may carry;
- one DaemonSet per node is node infrastructure, not an app, and must not move
  with an app install/upgrade/uninstall;
- a catalog chart owns a Helm release the operator can uninstall, while the
  device plugin must outlive every app.

The catalog identity can technically render a `hostPath` DaemonSet into a
privileged app namespace (the admission policy in `app-admission.yaml` does not
deny `hostPath`), so this boundary is a **design rule with a validation gap**:
the follow-up implementation should extend `naslos-helm-app-isolation` to refuse
resource requests for `gpu.intel.com/*`, `nvidia.com/gpu` and `devic.es/*` from
the chart identity, so only platform code can hand out a GPU.

Rejected alternative: the **NVIDIA GPU Operator**. It brings the driver, toolkit,
device plugin, GFD, DCGM and MIG manager. On Talos the driver and toolkit must be
extensions anyway (`driver.enabled=false`, `toolkit.enabled=false`,
`hostPaths.driverInstallDir=/usr/local`), so for a single node it is a large
control plane for the device plugin and NFD that we can template ourselves.
Revisit only if DCGM metrics become a requirement.

### 4.3 Resource names and what a pod must say

Extended resources are integers, `limits`-only (or `requests == limits`), never
overcommitted, and the scheduler does not share them:

```yaml
resources:
  limits:
    gpu.intel.com/i915: 1        # or nvidia.com/gpu: 1
```

Practical constraints the chart templates must respect:

- A pod that requests an extended resource in `requests` only is rejected.
- A namespace `ResourceQuota` tracks only the extended resources it lists
  (`requests.<name>`); an unlisted GPU resource is unbounded. The per-app quota
  (`naslos-app-quota`) therefore needs the GPU key added, or one app can take
  every slice of a time-sliced GPU.
- Device nodes are created with the **host** uid/gid. A non-root app (Jellyfin,
  Immich ML, Frigate ship non-root images) needs the host `render`/`video` GID
  via `securityContext.supplementalGroups` (or the image's own GID). Forgetting
  this is the classic "VAAPI initialises, then `Permission denied`" failure and
  must be a documented chart value, not a guess.

### 4.4 Sharing between several apps

One physical GPU, several apps (Jellyfin + Frigate + Immich on a NAS is the
normal case):

| Mechanism | Vendor | Behaviour | Risk |
| --- | --- | --- | --- |
| `-shared-dev-num=N` (Intel) | Intel | N pods may hold the same GPU | No isolation; media workloads contend for the fixed-function engines |
| `count:` on a generic device | AMD | N allocations of the same node | Same |
| `sharing.timeSlicing.resources[].replicas=N` | NVIDIA | CUDA time-slicing, `N` replicas advertised | **No memory or fault isolation** — one crash/OOM takes the others |
| `sharing.mps` | NVIDIA | Space partitioning, per-client memory cap | Experimental in the plugin, not for consumer cards/MIG |
| MIG | NVIDIA | True partitioning | Datacenter A/H cards only; not a NAS case |

Design: sharing is **opt-in per app**, expressed as "shared transcode slot"
rather than "a GPU". The API advertises `capacity` and `used` per resource
(§5.1) and refuses an install that would exceed the configured slice count
(§5.3, §5.5).

---

## 5. Naslos API and UI

### 5.1 Discovery endpoint

Mirror the existing preflight pattern (`GET /api/virt/capabilities` →
`vmd::Capabilities`): one owner-gated read that never fails with a 500 for
"hardware absent".

`GET /api/gpu` →

```json
{
  "available": true,
  "sampledAt": "2026-11-29T00:00:00Z",
  "extensions": { "i915": "20261124-v1.14.8", "intel-ucode": "20261110" },
  "schematic": "e9b0…",
  "drivers": [{ "kernelModule": "i915", "loaded": true }],
  "devices": [
    {
      "vendor": "intel",
      "model": "AlderLake-S GT1",
      "pciAddress": "0000:00:02.0",
      "renderNode": "/dev/dri/renderD128",
      "card": "/dev/dri/card0",
      "vramMiB": null,
      "kmd": "i915",
      "usableFor": ["transcode"]
    }
  ],
  "resources": [
    { "name": "gpu.intel.com/i915", "capacity": 3, "allocatable": 2 }
  ],
  "plugins": [
    { "name": "intel-gpu-plugin", "ready": true }
  ],
  "error": null
}
```

Sources, in order of preference — all already reachable from the API:

1. **Node labels**: Talos publishes `extensions.talos.dev/<name>=<version>` and
   the `extensions.talos.dev/schematic` annotation on the Node object, so the
   extension set is readable with `nodes get` (already granted, read-only, to
   `FR-APP-22`).
2. **Node allocatable**: `resources` above is the advertised extended-resource
   count — this is the only source that proves the *plugin* is healthy, not just
   that the module loaded.
3. **`talosctl get pcidevices`**: the API already drives a Talos client
   (`rust/api/src/talos.rs`) for disks, so a PCI read is a small addition and
   gives model/PCI address/driver for the UI.
4. **`/dev/dri` presence**: a device-node check; when the module is loaded but
   no render node exists (headless iGPU quirk) the API must say so.

`available:false` + `error` when there is no GPU, no plugin, or the Talos read
fails — identical to `/api/apps/usage` so the UI can hide the GPU column instead
of erroring. Never a 500.

### 5.2 Catalog schema: a typed GPU request

`naslos-app.yaml` grows one optional block. It is declarative *intent*, not a
device path:

```yaml
gpu:
  vendor: intel        # intel | amd | nvidia
  purpose: transcode   # transcode | detect | ml
  count: 1             # default 1
  shared: true         # accept a shared slice; false = exclusive
  runtimeClass: nvidia # only for nvidia; the API sets it
```

Why not free-form values: `sanitize_client_values`
(`rust/api/src/apps.rs`) strips every key that is not in the schema, plus
platform-sensitive keys such as `hostPath` and `privileged`, *even when a schema
declares them*. The existing precedent is `resources`, `datasets` and
`persistence.*.storageClass`, which the API removes before the whitelist run and
re-injects itself. GPU must follow that path — **the chart never receives a
device path from a client.**

### 5.3 What the API injects

At install/upgrade the API resolves the catalog `gpu` block against
`GET /api/gpu` and injects, outside the client whitelist:

```yaml
gpu:
  enabled: true
  vendor: intel
  resource: gpu.intel.com/i915    # or nvidia.com/gpu, devic.es/dri
  count: 1
  runtimeClassName: ""            # "nvidia" for NVIDIA
  supplementalGroups: [993]       # host render GID, from discovery
```

and, for the chart's own pod template, the chart renders
`resources.limits[{{ .Values.gpu.resource }}]: {{ .Values.gpu.count }}`.
Validation before Helm runs (a 400/`202` job failure, never a Pending pod):

- the requested `vendor` has a device present in `/api/gpu`;
- `purpose` is in that device's `usableFor`;
- `count` ≤ remaining capacity (or `shared` for a shared slice);
- `runtimeClass` is only set for NVIDIA and only when the `nvidia` RuntimeClass
  exists;
- the namespace's quota has room for the GPU key.

### 5.4 Which charts need what

The official `NaslosCharts` source is empty in this tree, so this is the target
matrix for the catalog work, not a description of shipped charts.

| App | Acceleration | Needs | Notes |
| --- | --- | --- | --- |
| Jellyfin | QSV, VAAPI, NVENC | Intel/AMD: `renderD128` + `supplementalGroups`; NVIDIA: `nvidia.com/gpu` + `runtimeClassName` (its image already sets `NVIDIA_DRIVER_CAPABILITIES=all`; the minimum that works is `compute,video,utility`) | Device string differs per vendor (`/dev/dri/renderD128` vs NVENC); the API's `gpu.resource` is what the template keys off. |
| Plex | QSV, VAAPI, NVENC | same; **Plex Pass** required for hardware transcoding | Same device requirements; license gate is the operator's. |
| Immich | ML (OpenVINO/CUDA/ROCm) + optional video transcode | `renderD128` for inference; NVIDIA for CUDA; `VIDEO_GPU`/`MACHINE_LEARNING_DEVICE` style keys | Two consumers per app (ML container + transcode), so the catalog block may need `count > 1` or two named requests. |
| Frigate | VAAPI/QSV decode + OpenVINO on GPU/NPU; NVIDIA preset | `renderD128` (+ `/dev/kfd` for ROCm) and the detector preset | OpenVINO on GPU needs the render node *and* the right `LIBVA_DRIVER_NAME`; multi-GPU ordering trap applies. |
| (future) Tdarr / HandBrake / Ollama | transcode / compute | same primitives | Should not need new mechanism. |

Every one of these is a **chart-side** change in a separate repo; the platform
contract is `gpu.enabled` + `gpu.resource` + `gpu.count` + `gpu.runtimeClassName`
+ `gpu.supplementalGroups`.

### 5.5 UI

- **Hardware card** (Settings → System, next to the virtualization
  capabilities card): vendor, model, driver, `renderD128`, extension versions,
  advertised capacity, used/capacity, and a "no GPU detected" state that
  explains what was checked (module, `/dev/dri`, plugin).
- **Catalog install dialog**: when a chart declares `gpu`, show the vendor and
  the shared/exclusive choice, the remaining capacity, and refuse the install
  inline when nothing matches. Never render a free-text device field.
- **Installed drawer**: show the GPU resource and count next to the CPU/memory
  editor (`FR-APP-25` pattern), and the scheduler reason when a pod is Pending
  on `Insufficient gpu.intel.com/i915`.
- **Warning states**: shared slice chosen but only one GPU present; NVIDIA
  chosen with `available:false`.

---

## 6. Security review

### 6.1 Device access

- A render node (`/dev/dri/renderD128`) grants GPU memory and command submission
  — it does **not** grant modeset/KMS, so it is the correct least-privilege
  device. `card0` is only needed by apps that also want display control; the
  design passes the render node by default.
- Device plugins mount device nodes at the **runtime**, so the app pod is PSA
  `baseline`-clean. That is the whole reason for rejecting `hostPath`.
- The plugins themselves are privileged DaemonSets with `/dev` and the kubelet
  device-plugin socket. They must run in `naslos-privileged` under the chart's
  identity, never as a catalog chart. That is a design rule today, not an
  enforced one: the chart identity *can* render a `hostPath` DaemonSet (see
  §4.2), so the implementation must add an admission check rather than rely on
  the existing policy.
- A container in a privileged namespace that can set
  `NVIDIA_VISIBLE_DEVICES=all` sees **every** GPU on the node. The API must
  reject GPU-related env keys from the client env path (`FR-APP-26` already
  rejects names the chart sets; extend that to device-selection variables).

### 6.2 The `bpf_jit_harden` sysctl (NVIDIA-only, security-relevant)

The `release-1.14` NVIDIA toolkit README states that `nvidia-container-cli`
loads BPF programs and needs a relaxed setting:

```yaml
apiVersion: v1alpha1
kind: SysctlConfig
params:
  net.core.bpf_jit_harden: "1"
```

(`SysctlConfig` is a singleton document — unlike `KernelModuleConfig` it has no
`name:` field in the v1.14 reference.)

That weakens a KSPP hardening default (the upstream README itself warns about
this). Consequences for the design:

- It must be **conditional on the NVIDIA path**, never in the base schematic or
  the Intel/AMD overlays, and it must be called out in the **release notes** and
  the security review (this section; a proposed `FR-GPU` MUST in §11) as a
  deliberate hardening relaxation. `CREDITS.md` is a third-party licence index
  and is not where a sysctl change belongs — its GPU entries are the driver and
  plugin attributions in §6.4.
- If the runtime path is replaced by CDI/NRI (v1.15 direction) the requirement
  may disappear; re-check it at every Talos bump rather than carrying it
  forever.
- Record the sysctl in `docs/deployment.md` and the GPU hardware card's
  diagnostics, because a missing sysctl shows up as an opaque
  `nvidia-container-cli` failure, not as a pod-scheduling error.

### 6.3 Isolation and side channels

- Time-slicing/MPS and `-shared-dev-num` give no memory or fault isolation:
  co-tenant apps read each other's freed GPU memory in principle and share a
  crash domain. This must be stated in the UI when `shared: true`.
- For multi-tenant or untrusted apps, the honest answer is "exclusive device"
  (`count: 1`, no sharing), not a stronger partition: MIG is datacenter-only,
  and SR-IOV on consumer GPUs is not a NAS feature.
- The `/dev/dri` fallback in the privileged pool removes the PSA boundary
  entirely; it is the most privileged form of app install and needs its own
  confirmation, mirroring `privilegedConfirmed`.

### 6.4 NVIDIA driver blobs and licensing → CREDITS.md

- The NVIDIA **kernel modules** have two flavours: OSS (dual MIT/GPLv2,
  `nvidia-open-gpu-kernel-modules`) and proprietary (`nonfree-kmod-nvidia`).
- The **userspace driver libraries** shipped by `nvidia-container-toolkit` remain
  proprietary under the NVIDIA driver license, regardless of the kernel-module
  flavour. Talos itself notes that enabling NVIDIA support is bound by the
  NVIDIA EULA.
- Consequence for this repo (AGENTS "Credits rule"): the change that adds the
  GPU extensions must, **in the same commit**, add rows to `CREDITS.md` for
  `siderolabs/nvidia-open-gpu-kernel-modules-<track>`,
  `siderolabs/nvidia-container-toolkit-<track>`, and (if used)
  `nonfree-kmod-nvidia-<track>` and `nvidia-fabricmanager-<track>`, record the
  EULA link, and bump `Last reviewed`. Same for `siderolabs/i915`,
  `siderolabs/xe`, `siderolabs/amdgpu`, `siderolabs/mei`, `intel-ucode`,
  `amd-ucode` (Intel/AMD firmware redistribution terms) and the device-plugin
  images that become chart dependencies (`intel-gpu-plugin`, NVIDIA
  `k8s-device-plugin`, `squat/generic-device-plugin` — Apache-2.0 upstream).
- Firmware blobs from `linux-firmware` carry mixed per-vendor licenses; the
  upstream package's license file governs and must be cited, not assumed.

### 6.5 Operational security

- Microcode extensions are a security update channel: a pinned Talos version
  must not be left behind once the schematic carries them.
- Driver upgrades are tied to Talos upgrades (the kernel-module extension is
  built against a specific Talos release). There is no "update the GPU driver"
  button and there must not be: it would require a custom kernel or an
  out-of-tree module build.
- Audit: an install/upgrade that requests a GPU must record the vendor, resource
  and shared flag in the app record and the audit log (`FR-AUD`), because it
  grants access to shared host hardware.

---

## 7. Phased rollout

| Phase | Content | Exit gate |
| --- | --- | --- |
| **P0 — discovery** | §2 inventory; pick vendor; record it in `AI_Handoff.md` and this doc | Vendor, model, KMD and render node known; schematic variant chosen |
| **P1 — Intel/AMD transcode** | `i915`/`amdgpu` (+ microcode) in the schematic, new schematic id, `KernelModuleConfig`, device plugin in `naslos-privileged`, `GET /api/gpu`, API injection, Jellyfin live drill | A Jellyfin transcode runs on the GPU (`intel_gpu_top` shows Video/VideoEnhance; `vainfo` lists the profile); CPU stays low |
| **P2 — NVIDIA NVENC** | NVIDIA extensions, `CRICustomizationConfig` handler, `RuntimeClass`, `SysctlConfig` for `bpf_jit_harden`, device plugin, sharing policy | `nvidia-smi` in a pod, NVENC session visible, `NVIDIA_DRIVER_CAPABILITIES` includes `video` |
| **P3 — product surface** | Catalog `gpu` block, quota key, admission check on the chart identity, UI hardware card, install dialog, drawer, Playwright | Playwright: hardware card states, refused install with no GPU, install → running |
| **P4 — VM passthrough (`FR-VMT-15`)** | IOMMU confirm, `vfio-pci` binding, per-VM device record, exclusive claim, audit | Separate release + separate security review; **mutually exclusive** with P1–P3 on the same device |

Phase 4 relationship (documented here, not designed in detail):
passthrough requires unbinding the host driver and giving the device to QEMU, so
the same GPU cannot serve app transcoding at the same time. The product rule must
be explicit: a device is either *app-visible* or *VM-bound*, an operator action
moves it between the two, and `GET /api/gpu` must report which. `docs/vm-parity.md`
already lists the prerequisites (IOMMU/ACS reporting, allow-listed device
record, exclusive reset, mandatory security review); this feature adds the
"claimed by apps" half of that state machine.

---

## 8. Acceptance tests

**Rust (API)**
- `gpu::discovery_*` — parsing of `talosctl get pcidevices`, node labels and
  allocatable into the `/api/gpu` shape; `available:false` + `error` on every
  failure path (no 500).
- `apps::gpu_injection_*` — the injected `gpu` object survives
  `sanitize_client_values`, a client-supplied `gpu.resource`/`gpu.devicePath` is
  stripped, and an NVIDIA request sets `runtimeClassName` while an Intel request
  does not.
- `apps::gpu_capacity_*` — install refused when vendor absent, purpose
  unsupported, or count above remaining capacity/quota.
- `apps::quota_*` extension — `requests.<gpu resource>` counted in the
  namespace quota.

**Chart render gate (`scripts/audit.sh`)**
- `check_gpu_rendering`: with `gpu.enabled=false` the chart renders no device
  plugin, no RuntimeClass and no `CRICustomizationConfig`; with
  `gpu.vendor=intel` it renders the Intel plugin DaemonSet in
  `naslos-privileged` and **no** `hostPath` in any baseline app namespace; with
  `gpu.vendor=nvidia` it renders exactly one RuntimeClass named `nvidia` and
  never sets `default_runtime_name`.
- `check_gpu_admission`: the `naslos-helm-app-isolation` policy refuses a pod
  whose `resources.limits` name a GPU extended resource, so a catalog chart
  cannot claim a device directly.
- `check_release_schematic`: `SCHEMATIC_ID` in `build-install-pack.sh` equals the
  id the template's `machine.install.image` names (the existing gate, tightened
  to also assert it equals `values-vm.yaml` `release.schematicId`).

**Playwright (live)**
- Hardware card: with no GPU it shows the unavailable state naming the three
  checked sources; with a GPU it shows model, driver, render node and capacity.
- Install dialog: a GPU chart offers vendor/shared choice and refuses an
  install when capacity is exhausted, with no POST.
- Installed drawer: GPU resource/count visible and editable under the same
  upgrade path as CPU/memory.

**Live drill (node)**
- `talosctl get extensions` lists the vendor extension at the Talos version.
- `talosctl get pcidevices` shows the device with the expected driver.
- A pod requesting the resource is `Running`; a second pod beyond capacity stays
  `Pending` with `Insufficient <resource>`.
- Transcode proof: `intel_gpu_top` / `radeontop` / `nvidia-smi` show engine use
  during playback; `vainfo`/`nvidia-smi` inside the container.
- PSA proof: the same chart with a `hostPath: /dev/dri` overlay is **rejected**
  in a baseline namespace and admitted only in the privileged pool.
- Upgrade drill: `talosctl upgrade` to the new schematic keeps the extension and
  the node returns Ready; the installer pack's schematic id matches.

---

## 9. Failure and degradation rules

- No GPU, no extension, no plugin, or an unreadable Talos API ⇒
  `GET /api/gpu` returns `available:false` + `error`; the UI hides GPU controls;
  a GPU-declaring catalog entry renders "requires a GPU" and cannot be installed.
- A catalog chart that expects `gpu.*` values when `gpu.enabled=false` must
  render without the resource (charts must default to no GPU), so an app can be
  installed and later reconfigured when a GPU is added.
- The device plugin DaemonSet is optional and tolerates a node with no GPU
  (NVIDIA: `failOnInitError` must be `false` if it runs on a non-GPU node;
  Intel/AMD DaemonSets are no-ops without the device).
- A missing RuntimeClass with `runtimeClassName: nvidia` must fail the install
  pre-flight, not leave pods stuck in `CreateContainerError`.

---

## 10. Risks

| # | Risk | Mitigation |
| --- | --- | --- |
| R1 | The schematic id is part of the installer contract; a change forces a coordinated same-version Naslos-Installer release and a node reboot | Treat as a release-level feature, not a chart change; land it in one release with `docs/installer-contract.md` + `docs/bootstrap.md`; `check-release-version.sh` and the pack gate stay authoritative |
| R2 | Extension availability for the exact Talos patch (driver `-<talos-release>` suffix) | Pin Talos and the extension track together; a Talos bump is a driver bump and needs its own drill |
| R3 | Two vendor stacks in one image bloat it and couple their upgrade cadence | Variant A: one vendor per schematic |
| R4 | One GPU, many apps contending | Shared-slice capacity accounting, exclusive mode, and a UI warning; refuse over-capacity installs |
| R5 | Consumer NVIDIA NVENC session cap (a driver limit, not a Naslos one) | Document the cap; error surfaces in the app, not the platform; do not promise a stream count |
| R6 | Non-root app images cannot open the render node | Inject `supplementalGroups` from discovery; a documented chart value |
| R7 | `renderD128` ordering is not stable on mixed-GPU hosts | Discovery reports PCI address → render node; inject the stable `/dev/dri/by-path` relation; document the trap |
| R8 | Intel KMD/UMD mismatch (`i915` vs `xe`; `i965` vs `iHD`) | Discovery reports the KMD; the chart sets the matching device/driver string; drill per generation |
| R9 | Time-slicing gives no isolation | Explicit opt-in + warning; exclusive default for multi-tenant installs |
| R10 | Passthrough and transcoding are mutually exclusive per device | Report device ownership in `/api/gpu`; make moving a device an audited operator action |
| R11 | A privileged-namespace GPU app with `NVIDIA_VISIBLE_DEVICES=all` sees all GPUs | Reject device-selection env from the client path |
| R12 | Driver/firmware licensing drift | CREDITS.md rows + `Last reviewed` in the same change |

---

## 11. Proposed requirements (`[OPEN]`, proposals only)

These are written in `docs/spec.md` style so a later change can adopt them
verbatim. **None is implemented and `docs/spec.md` is not edited here.**

- **FR-GPU-01** — The node's GPU capabilities MUST be reported on
  `GET /api/gpu`: per device the vendor, model, PCI address, kernel driver,
  render/card node and usable purposes; the installed GPU-related extensions and
  the schematic id (from the node's `extensions.talos.dev/*` labels and
  annotation); and the advertised extended-resource capacity/allocatable. The
  endpoint MUST answer **200** with `available:false` + `error` when no GPU or
  plugin is present, and MUST NOT fail with a 5xx. **[OPEN]**
- **FR-GPU-02** — GPU support MUST be delivered by the Image Factory schematic
  (`bootstrap/schematic/naslos.yaml`), MUST load the required modules through
  `KernelModuleConfig` documents (not a deprecated `.machine.kernel` block), and
  MUST keep the NVIDIA kernel-module and toolkit extensions on the same driver
  version and track. A schematic change MUST update every pinned schematic id
  and the installer contract in the same release; the installed schematic id
  MUST be exposed for verification. **[OPEN]**
- **FR-GPU-03** — App GPU access MUST use a device plugin in the PSA `baseline`
  namespaces; a `hostPath` device mount MUST be refused there by PSA and MUST be
  accepted only in a privileged app namespace after an explicit confirmation.
  The device plugins MUST run as chart-owned workloads in `naslos-privileged`,
  and a catalog chart MUST NOT be able to install one. **[OPEN]**
- **FR-GPU-04** — A catalog entry MAY declare `gpu: {vendor, purpose, count,
  shared, runtimeClass}`. The API MUST resolve it against `GET /api/gpu` and
  inject the platform-owned `gpu` Helm values (resource name, count, runtime
  class, supplemental groups); client-supplied GPU/device/path keys MUST be
  stripped by the values whitelist, and an install that cannot be satisfied
  MUST fail before Helm runs. **[OPEN]**
- **FR-GPU-05** — GPU requests MUST be bounded per app namespace: the
  `naslos-app-quota` MUST carry `requests.<gpu resource>` for each advertised
  GPU resource, and the API MUST refuse an install/upgrade above remaining
  capacity. Sharing MUST be explicit per app and the UI MUST state that a shared
  slice has no memory or fault isolation. **[OPEN]**
- **FR-GPU-06** — NVIDIA workloads MUST select a `nvidia` RuntimeClass
  registered via `CRICustomizationConfig`; the platform MUST NOT make the NVIDIA
  runtime the node default, and MUST reject a GPU install whose RuntimeClass is
  absent. **[OPEN]**
- **FR-GPU-07** — The NVIDIA-only `net.core.bpf_jit_harden=1` sysctl that the
  `nvidia-container-cli` path needs MUST be applied by a `SysctlConfig` document
  only on a node that installs the NVIDIA extensions, MUST NOT appear in the
  base schematic or the Intel/AMD variants, and MUST be recorded in the release
  notes as a deliberate relaxation of a KSPP default. **[OPEN]**
- **FR-GPU-08** — Every GPU surface MUST degrade to "unavailable" without
  breaking unrelated features: discovery, the catalog entry, the install dialog
  and the drawer. A chart MUST render without a GPU resource when the platform
  feature is off. **[OPEN]**
- **FR-GPU-09** — The audit log and the app record MUST record the granted GPU
  vendor, resource and shared flag for every install/upgrade. **[OPEN]**
- **FR-GPU-10** — The change that adds GPU extensions MUST update `CREDITS.md`
  (extensions, firmware licences, the NVIDIA EULA and the device-plugin images)
  in the same commit. **[OPEN]**
- **FR-GPU-11** — A host GPU MUST be owned by exactly one consumer class:
  app-visible (device plugin) or VM-bound (`FR-VMT-15` passthrough). Moving a
  device between the two MUST be an explicit, audited operator action, and
  `GET /api/gpu` MUST report the current owner. **[OPEN]**

---

## 12. Open questions

1. **Which GPU is actually in the node?** Everything downstream is gated on §2.
   The design deliberately does not assume Intel.
2. **Is a second GPU planned?** It changes the sharing design (a dedicated
   transcode GPU plus a compute GPU is materially better than time-slicing one).
3. **One schematic or a schematic per vendor?** §3.2 Variant A vs B; B is a
   contract change for the installer.
4. **Device plugin or DRA?** Kubernetes 1.37 has DRA GA and an Intel DRA driver
   exists, but DRA on Talos needs writable CDI spec dirs and a driver deployment;
   device plugins are the conservative, documented path for this release.
5. **NVIDIA track**: `production` (595.112.07) vs `lts` (580.196.07) on
   v1.14.8 — parallel branches, with no `new-feature` track on this Talos line
   (§3.1). Must be pinned per release and recorded in `CREDITS.md`.
6. **Do we need DCGM/GPU metrics?** If yes, the GPU Operator trade-off (§4.2)
   reopens; otherwise `nvidia-smi`/`intel_gpu_top` remain drill-only.
7. **Should the hardware card trigger a Talos upgrade prompt** when a GPU is
   present but the extensions are missing? That is an `FR-UPD` interaction and
   needs its own decision.
8. **Does the app catalog get a `needsGpu` filter** so GPU apps are hidden (not
   just refused) on a GPU-less node?

---

## 13. Sources

Talos (v1.14 docs, extensions, kernel):

- NVIDIA GPU (OSS drivers), Talos v1.14:
  <https://docs.siderolabs.com/talos/v1.14/configure-your-talos-cluster/hardware-and-drivers/nvidia-gpu>
- NVIDIA GPU (proprietary drivers), Talos v1.14:
  <https://docs.siderolabs.com/talos/v1.14/configure-your-talos-cluster/hardware-and-drivers/nvidia-gpu-proprietary>
- NVIDIA Fabric Manager:
  <https://docs.siderolabs.com/talos/v1.14/configure-your-talos-cluster/hardware-and-drivers/nvidia-fabricmanager>
- System extensions (install/upgrade semantics, catalog and tiers):
  <https://docs.siderolabs.com/talos/v1.14/build-and-extend-talos/custom-images-and-development/system-extensions>
- Boot assets / Image Factory schematics:
  <https://docs.siderolabs.com/talos/v1.14/platform-specific-installations/boot-assets>
- `KernelModuleConfig` reference:
  <https://docs.siderolabs.com/talos/v1.14/reference/configuration/runtime/kernelmoduleconfig>
- Configuration document map (`.machine.kernel` → `KernelModuleConfig`):
  <https://docs.siderolabs.com/talos/v1.14/reference/configuration/document-map>
- Editing machine configuration (modules are never unloaded):
  <https://docs.siderolabs.com/talos/v1.14/configure-your-talos-cluster/system-configuration/editing-machine-configuration>
- Containerd / `CRICustomizationConfig`:
  <https://docs.siderolabs.com/talos/v1.14/configure-your-talos-cluster/images-container-runtime/containerd>
- `SysctlConfig` reference:
  <https://docs.siderolabs.com/talos/v1.14/reference/configuration/runtime/sysctlconfig>
- `nvidia-container-toolkit` extension README on the `release-1.14` branch
  (RuntimeClass, `nvidia-container-runtime` package, `bpf_jit_harden`):
  <https://github.com/siderolabs/extensions/blob/release-1.14/nvidia-gpu/nvidia-container-toolkit/README.md>
- `nvidia-container-toolkit` extension README on `main` (CDI/NRI, no toolkit,
  no RuntimeClass) — the v1.15 direction:
  <https://github.com/siderolabs/extensions/blob/main/nvidia-gpu/nvidia-container-toolkit/README.md>
- Adding a kernel module (extension packaging, signed modules):
  <https://docs.siderolabs.com/talos/v1.14/build-and-extend-talos/custom-images-and-development/kernel-module>
- Talos extension catalog and per-extension packages/digests:
  <https://github.com/siderolabs/extensions>
  - `drm/i915`, `drm/xe`, `drm/amdgpu`, `drm/…`, `drivers/mei`
  - `nvidia-gpu/nvidia-modules/{production,lts}` (v1.14.8; `new-feature` is
    `main`-only)
  - `nvidia-gpu/nonfree/kmod-nvidia/{production,lts}`
  - `nvidia-gpu/nvidia-container-toolkit/{production,lts}`
  - `firmware/intel-ucode`, `firmware/amd-ucode`
- Image Factory's resolved extension listing for Talos v1.14.8 (authoritative
  per-track NVIDIA pins, and proof that no `new-feature` track is published for
  this release):
  <https://factory.talos.dev/version/v1.14.8/extensions/official>
- Talos kernel build config (`CONFIG_DRM_I915=m`, `CONFIG_DRM_AMDGPU=m`,
  `CONFIG_DRM_XE=m`):
  <https://github.com/siderolabs/pkgs/blob/release-1.14/kernel/build/config-amd64>
- Extension names as node labels/annotations
  (`extensions.talos.dev/<name>`, `extensions.talos.dev/schematic`):
  <https://docs.siderolabs.com/talos/v1.8/getting-started/what's-new-in-talos>
- Device plugins guide (generic device plugin on Talos):
  <https://docs.siderolabs.com/kubernetes-guides/advanced-guides/device-plugins>
- `talosctl` resource model (`talosctl get pcidevices` as `lspci`):
  <https://docs.siderolabs.com/talos/v1.12/learn-more/talos-for-linux-admins>

Kubernetes:

- Pod Security Standards (`baseline`: hostPath volumes forbidden):
  <https://kubernetes.io/docs/concepts/security/pod-security-standards/>
- Device plugins (extended resources, no sharing, integer-only):
  <https://kubernetes.io/docs/concepts/extend-kubernetes/compute-storage-net/device-plugins/>
- Schedule GPUs (limits-only, `requests == limits`):
  <https://kubernetes.io/docs/tasks/manage-gpus/scheduling-gpus/>
- Resource quotas for extended resources (`requests.<name>` only):
  <https://kubernetes.io/docs/concepts/policy/resource-quotas/>
- Assign devices to pods (extended resources / DRA):
  <https://kubernetes.io/docs/tasks/configure-pod-container/assign-resources/>

Device plugins and vendor documentation:

- Intel GPU plugin (resources `gpu.intel.com/i915|xe`, `-shared-dev-num`,
  `-bypath`, KMD/UMD matching, CDI):
  <https://intel.github.io/intel-device-plugins-for-kubernetes/cmd/gpu_plugin/README.html>
- Intel GPU plugin CDI spec:
  <https://intel.github.io/intel-device-plugins-for-kubernetes/cmd/gpu_plugin/cdi.html>
- Intel plugin repository (NFD overlays, operator):
  <https://github.com/intel/intel-device-plugins-for-kubernetes>
- Generic device plugin (`/dev/dri`, resource domain `devic.es`):
  <https://github.com/squat/generic-device-plugin>
- NVIDIA device plugin (RuntimeClass, time-slicing, MPS, `nvidia.com/gpu`):
  <https://github.com/NVIDIA/k8s-device-plugin>
- NVIDIA GPU Operator (Talos path: driver/toolkit disabled):
  <https://docs.nvidia.com/datacenter/cloud-native/gpu-operator/latest/getting-started.html>
- NVIDIA driver license (EULA, referenced by the Talos GPU guides):
  <https://www.nvidia.com/en-us/drivers/nvidia-license/>

Application requirements:

- Jellyfin hardware acceleration overview (QSV, VAAPI, NVENC):
  <https://jellyfin.org/docs/general/post-install/transcoding/hardware-acceleration/>
- Jellyfin NVIDIA/NVENC guide (`NVIDIA_DRIVER_CAPABILITIES=all`, device list):
  <https://jellyfin.org/docs/general/post-install/transcoding/hardware-acceleration/nvidia>
- Plex hardware-accelerated streaming (VAAPI/NVENC, Plex Pass):
  <https://support.plex.tv/articles/115002178853-using-hardware-accelerated-streaming>
- Frigate video decoding presets (VAAPI/QSV/NVIDIA, `renderD128`):
  <https://docs.frigate.video/configuration/hardware_acceleration_video/>
- Frigate detector docs (OpenVINO on Intel GPU, `/dev/dri` + `/dev/kfd`):
  <https://docs.frigate.video/configuration/object_detectors/>
- Frigate GPU troubleshooting (render-node ordering):
  <https://docs.frigate.video/troubleshooting/gpu>

Repository references:

- `bootstrap/schematic/naslos.yaml`, `bootstrap/installer/naslos-installer.yaml.tmpl`,
  `bootstrap/vm/naslos-vm.yaml`, `scripts/build-install-pack.sh`
- `docs/installer-contract.md` §1, §6, §7
- `docs/spec.md` §3.4 (`FR-APP`), §3.11 (`FR-UPD`), §3.13 (`FR-VMT-15`)
- `docs/vm-parity.md` → "PCIe / USB / GPU passthrough"
- `charts/naslos/templates/app-isolation.yaml`, `app-admission.yaml`
- `rust/api/src/catalog.rs`, `rust/api/src/apps.rs`
  (`sanitize_client_values`), `rust/api/src/talos.rs`, `rust/api/src/vmd.rs`
