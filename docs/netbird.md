# NetBird remote access on Talos (N0 spike findings)

**Date:** 2026-12-18
**Branch:** `spike/netbird-talos` (docs only)
**Scope:** N0 of the 1.0 roadmap. The production node was not contacted. Every
result below is based on the Image Factory API and pinned upstream sources;
findings that require a live node were marked **UNVERIFIED-needs-scratch-VM**
with an exact drill in [Scratch VM drill plan](#scratch-vm-drill-plan). The
2026-12-27 scratch-VM drill ran and its results are recorded in
[Scratch VM live drill results](#scratch-vm-live-drill-results-2026-12-27);
findings 4 and 5 remain PARTIAL (no second peer was enrolled).

**N1 status (2026-12-27, pin updated 2026-12-31):** N1 landed the NetBird
extension in `bootstrap/schematic/naslos.yaml` and paired it with a Talos patch
bump: the pack pin was Talos **v1.14.8** with schematic
**`e9b08940bd0f10cfa3737d241ae24887f63a018a0ec11a13319c0a806b510c21`**. Release
0.9.1 moves the pin to Talos **v1.15.0** with the same schematic (Image Factory
resolves `zfs 2.4.5-v1.15.0` and `netbird 0.85.0` at v1.15.0) and the installer
image to `factory.talos.dev/metal-installer/<schematic>:v1.15.0`. The N0
evidence below was gathered at `v1.14.7` with the earlier ZFS-only schematic
`4dd8e3a8b6203d3c14f049da8db4d3bb0d6d3e70c5e89dfcc1e709e81914f63c`; those
references are **historical** and kept as the spike record.

**User guide:** the step-by-step household walkthrough (create account, setup
key and group, recommended policy, connect/status/disconnect, phones and
laptops, Private app exposure, raw-IP rescue and removal) is in
[user-guide.md](user-guide.md#remote-access-netbird).

Upstream pins used for evidence (historical, N0):

- Talos `v1.14.7` (the pack pin, `scripts/build-install-pack.sh:55`; web-upgrader
  release fact, `charts/naslos/values-vm.yaml:275`).
- `siderolabs/extensions` `v1.14.7`, NetBird extension `network/netbird`.
- NetBird `v0.82.0` (the extension's bundled client version at Talos `v1.14.7`).
- Cilium `v1.20.2` (the pinned CNI, `bootstrap/cilium/cilium.yaml:1088`).

Production identifiers (node address, local domain, public app domains) are
deliberately replaced with placeholders (`<node-lan-ip>`, `<domain>`,
`<nas-domain>`, `<node-netbird-ip>`, `<peer-netbird-ip>`).

## Summary

| # | Question | Result |
| --- | --- | --- |
| 1 | `siderolabs/netbird` extension at the pinned Talos version and new schematic ID | **PROVEN** |
| 2 | Does an `ExtensionServiceConfig` change need a reboot or only a service restart? | **PROVEN** — service restart, no reboot |
| 3 | Can the web upgrader move a node to a new schematic at the **same** Talos version? | **REFUTED** as currently implemented; pair with a Talos patch bump (or change the upgrader) |
| 4 | Does a NetBird peer reach Traefik hostPort 443 through `wt0`, and what source IP do Traefik/NetworkPolicies see? | **PARTIAL** (2026-12-27 drill: hostPort 443 on the overlay IP answers, node-local; Cilium selects `wt0`; the peer source IP is not yet captured) |
| 5 | Do Talos API :50000 and the dashboard work through NetBird with a NetBird policy? | **PARTIAL** (2026-12-27 drill: the Talos API mTLS listener answers on the overlay IP, node-local; the peer path and policy are not yet exercised) |
| 6 | Where is enrolment state persisted, and can `NB_SETUP_KEY` be removed after enrolment? | **PROVEN** (state paths + document replacement; live 2026-12-27: key removed, same overlay IP after reboot) |
| 7 | How does the API read `ext-netbird` state and the `wt0` address? | **PROVEN** (2026-12-27 live shapes: `svc` `running: true`/`healthy: false`/`unknown: true`, `AddressStatus` `wt0/<ip>/16`, config status `phase: running`, `specVersion: "1"`) |

## Spike findings

### 1. Extension availability and schematic ID — PROVEN

**Talos pin and schematic at N0 (historical).** At N0 the pack pinned Talos
`v1.14.7` (`scripts/build-install-pack.sh:55`, `bootstrap/vm/naslos-vm.yaml:47`,
`bootstrap/installer/naslos-installer.yaml.tmpl:52`), and the schematic with
ZFS only (`bootstrap/schematic/naslos.yaml:10-15`) hashed to the historical
ZFS-only ID
`4dd8e3a8b6203d3c14f049da8db4d3bb0d6d3e70c5e89dfcc1e709e81914f63c`
(`scripts/build-install-pack.sh:56`, `charts/naslos/values-vm.yaml:277`,
`docs/installer-contract.md:256-260`). N1 superseded both: the pack now pins
Talos `v1.14.8` (now `v1.15.0` since 0.9.1) and schematic
`e9b08940bd0f10cfa3737d241ae24887f63a018a0ec11a13319c0a806b510c21`.

**Extension is listed for v1.14.7.** The Image Factory official extension list
at <https://factory.talos.dev/version/v1.14.7/extensions/official> reports:

- `siderolabs/netbird` → `ghcr.io/siderolabs/netbird:0.82.0`
- `siderolabs/zfs` → `ghcr.io/siderolabs/zfs:2.4.4-v1.14.7`

The same list at `v1.14.8` reports the same NetBird `0.82.0` (and ZFS
`2.4.4-v1.14.8`). At v1.15.0 the list reports NetBird `0.85.0` and ZFS
`2.4.5-v1.15.0`; the schematic ID is unchanged because it hashes only
`bootstrap/schematic/naslos.yaml`. So the extension is available at the pin and
survives Talos version bumps unchanged.

The extension is documented to be configured through an
`ExtensionServiceConfig` ([Extension Services](https://docs.siderolabs.com/talos/v1.14/build-and-extend-talos/custom-images-and-development/extension-services);
`siderolabs/extensions` `v1.14.7` `network/netbird/README.md:11-40`, which uses
`NB_SETUP_KEY` for Cloud and `NB_MANAGEMENT_URL` for self-hosted management;
the README's `NB_ADMIN_URL` feeds a deprecated, no-op flag in NetBird
`v0.82.0`, `client/cmd/root.go:160-161`) and its service manifest is named
`netbird`, entrypoint `netbird up --foreground-mode`, with `NB_SETUP_KEY`
supplied as container environment (`network/netbird/netbird.yaml:1-63`).

**New schematic accepted by the Image Factory.** Posting the current schematic
reproduces the pinned ID; posting the same schematic plus
`siderolabs/netbird` returns a new ID:

```console
$ curl -sS -X POST --data-binary @bootstrap/schematic/naslos.yaml \
    https://factory.talos.dev/schematics
{"id":"4dd8e3a8b6203d3c14f049da8db4d3bb0d6d3e70c5e89dfcc1e709e81914f63c",
 ...}

$ cat > /tmp/netbird-schematic.yaml <<'EOF'
customization:
  systemExtensions:
    officialExtensions:
      - siderolabs/zfs
      - siderolabs/netbird
EOF
$ curl -sS -X POST --data-binary @/tmp/netbird-schematic.yaml \
    https://factory.talos.dev/schematics
{"id":"e9b08940bd0f10cfa3737d241ae24887f63a018a0ec11a13319c0a806b510c21",
 "schematic":"customization:\n    systemExtensions:\n        officialExtensions:\n            - siderolabs/zfs\n            - siderolabs/netbird\n"}

$ curl -sS https://factory.talos.dev/schematics/e9b08940bd0f10cfa3737d241ae24887f63a018a0ec11a13319c0a806b510c21
customization:
    systemExtensions:
        officialExtensions:
            - siderolabs/zfs
            - siderolabs/netbird
```

**New schematic ID:** `e9b08940bd0f10cfa3737d241ae24887f63a018a0ec11a13319c0a806b510c21`
(HTTP 201; GET returns the schematic). The schematic ID is a hash of the YAML,
so it is the same at `v1.14.7` and `v1.14.8`. The extension stays idle until an
`ExtensionServiceConfig` exists: its manifest declares
`depends: configuration: true` (`network/netbird/netbird.yaml:2-9`), and Talos
waits for `ExtensionServiceConfigStatus` before starting it (see finding 2).

**Live check (N1, not N0):** boot the new schematic on a scratch VM and confirm
`talosctl get extensions -o json` lists `netbird` `0.82.0`; no live node was
available for N0.

### 2. `ExtensionServiceConfig` applies with a service restart, not a reboot — PROVEN

**Talos apply behaviour (v1.14).** Machine configuration is applied to the
running node without a reboot; `--mode=no-reboot`/`auto` apply immediately, and
the `reboot` mode was removed in 1.14 (Talos docs: [Edit Machine
Configuration](https://docs.siderolabs.com/talos/v1.14/configure-your-talos-cluster/system-configuration/editing-machine-configuration);
the v1.14 CLI exposes `auto, no-reboot, staged, try`,
`website/content/v1.14/reference/cli.md:28,2975`). A reboot is only needed for
changes Talos cannot apply live; an extension service environment change is
handled by controllers.

**Controller path (Talos `v1.14.7`):**

1. `ExtensionServiceConfigController` turns the machine config's
   `extensionServiceConfigs` documents into `runtime.ExtensionServiceConfig`
   resources (`internal/app/machined/pkg/controllers/runtime/extension_service_config.go:64-90`).
2. `ExtensionServiceConfigFilesController` renders config files and updates
   `ExtensionServiceConfigStatus.specVersion` from the resource's version
   (`.../runtime/extension_service_config_files.go:79-105`).
3. `ExtensionServiceController` loads the rootfs service manifests at boot,
   registers each service as `ext-<name>` (`.../runtime/extension_service.go:101-141`;
   service ID is `ext-` + `Name`, `internal/app/machined/pkg/system/services/extension.go:50-52`),
   then watches `ExtensionServiceConfigStatus`. When `specVersion` changes it
   calls `handleRestart`, which stops and starts the service; when the config
   is deleted it restarts with version `"nan"` (`extension_service.go:144-181,202-226`).
4. The service's `Condition` waits for
   `ExtensionServiceConfigStatus` when the manifest has
   `depends: configuration: true` (`services/extension.go:178-197`;
   `pkg/machinery/resources/runtime/condition.go:60-87`). The runner appends
   the document's `environment` to the manifest/machine environment
   (`services/extension.go:280-288,379-398`).

The NetBird extension manifest has `depends: configuration: true` and
`restart: always` (`siderolabs/extensions` `v1.14.7`,
`network/netbird/netbird.yaml:2-9,63`). Therefore:

- adding the document starts `ext-netbird` (no reboot);
- changing the document restarts `ext-netbird` (no reboot);
- deleting the document stops/restarts it into a waiting state, and the
  condition has no config status to satisfy, so `ext-netbird` does not run
  again until an `ExtensionServiceConfig` for `netbird` is re-applied.

**Existing API path.** The API already has the machinery N2 needs:
`TalosClient::patch_config` runs `talosctl patch machineconfig --patch @file
--mode <mode>` (`rust/api/src/talos.rs:557-559`; private inner at 572-592); the network settings flow
uses `--mode=no-reboot`/`try` with a watchdog (`rust/api/src/network/changes.rs:1-28`),
and the admin talosconfig is mounted at `/var/run/secrets/talos.dev/config`
via `TALOSCONFIG` (`charts/naslos/templates/api-deployment.yaml:259-267,675-679,782-788`;
resolved in `rust/api/src/talos.rs:789-808`).

**UX consequence:** "Connect" can take effect immediately (a few seconds of
`ext-netbird` restart), not after a reboot. "Disconnect" by deleting the
document stops the OS service immediately; the management server may keep
listing the peer as offline until its retention timeout, so N2 should document
that and the UI must not promise server-side deletion (D8 does not require a
NetBird API token; none is in scope).

**Scratch-VM confirmation:** drill 2 below checks uptime is unchanged and
`wt0` appears after applying the document.

### 3. Web upgrader cannot move to a new schematic at the same Talos version — REFUTED

**Current web-upgrader behaviour.** `upgrade/ops.rs::talos` exits early when
the running Talos version equals the pack's `talos_version`:

- `rust/api/src/upgrade/ops.rs:168-180` writes "Talos is already at the target
  version", calls `align_install_image`, waits for the node/agent and returns
  success **without** running `talosctl upgrade`.
- `align_install_image` only runs `talosctl patch machineconfig --mode
  no-reboot` to update `machine.install.image` (`rust/api/src/upgrade/ops.rs:797-813`).
  It does not install or boot the new installer/initramfs, so the running
  system extension set is unchanged.

The rest of the operation planner also refuses a same-version Talos step:

- `check_order("talos")` rejects `target_talos <= running`
  (`rust/api/src/server/system.rs:623-641`).
- A Naslos operation is refused unless the running Talos version equals the
  release pin (`server/system.rs:606-611`), and `system_steps_pending` compares
  only Talos/Kubernetes versions, not schematic IDs
  (`rust/api/src/system.rs:256-262`). `schematic_id` is exposed as a release
  fact (`rust/api/src/server/system.rs:66`, `api-deployment.yaml:430-431`) but
  is not compared to the node's running extensions.

So a new release with the new schematic but the **same** Talos pin:
upgrades Helm/values and reports its release facts, but leaves the node booted
from the old schematic.

**Talos itself can do a same-version image install.** `talosctl upgrade` has no
client-side same-version refusal; the installer preflight calls
`installerTalosVersion.UpgradeableFrom(hostTalosVersion)`
(`cmd/installer/pkg/install/preflight.go:120`), and 1.14's compatibility range
accepts hosts from 1.12.0 up to (not including) 1.16.0
(`pkg/machinery/compatibility/talos114/talos114.go:15-19`), so a 1.14 host
upgrading to the same 1.14 version passes preflight. That means a web-upgrader
code change could explicitly run `talosctl upgrade --image
factory.talos.dev/metal-installer/<new-schematic>:<same-version>` (and must handle
the A/B rollback detection carefully, because a retry would see the same
version).

**Release consequence (matches the roadmap instruction):** unless N1 also
changes the web upgrader, the schematic release **must pair with a Talos patch
bump** (for example `v1.14.7` → `v1.14.8`; both resolve NetBird `0.82.0`).
That makes `target_talos > running`, so `check_order` accepts the Talos
operation and `ops.rs::talos` runs the installer image with the new schematic.
`scripts/check-system-pins.sh:12,20-36` enforces
`rust/api/Dockerfile:37` `TALOSCTL_VERSION` ==
`scripts/build-install-pack.sh:55` `TALOS_VERSION` (and kubectl/Kubernetes
pins). `scripts/check-release-version.sh` checks release/image/values version
fields, not the Talos version; the installer `X.Y.Z` lockstep is the AGENTS.md
release rule.

### 4. NetBird peer → Traefik hostPort 443 through `wt0` and the source IP — PARTIAL (2026-12-27 drill: hostPort 443 on the NetBird IP and Cilium `wt0` selection proven; peer source-IP capture not run)

**What source analysis predicts.** A NetBird peer connecting to the node's
`<node-netbird-ip>` sends WireGuard-encrypted traffic to the NetBird client
running in the `ext-netbird` service. NetBird creates interface `wt0`
(`client/iface/configurer/name.go`, `WgInterfaceDefault = "wt0"`), assigns the
peer's overlay prefix (for example `100.x.y.z/16`,
`client/iface/wgaddr/address.go:49-52`; `client/iface/device/wg_link_linux.go:114-149`),
and `wt0` carries the account's `/16` connected route (`100.64.0.0/10` default
block, see [NetBird network
range](https://docs.netbird.io/manage/settings/networks#network-range)).

Traffic arriving on `wt0` with destination `<node-netbird-ip>:443` should be
DNATed by Cilium's eBPF hostPort replacement to the Traefik pod on that port.
Source-level checks for Cilium `v1.20.2`:

- Cilium auto-detects new devices at runtime (`--devices` is empty in this
  repo: `bootstrap/vm/naslos-vm.yaml:349-355`,
  `bootstrap/cilium/cilium.yaml:223`). `devices_controller` watches netlink
  links/addresses/routes and selects a device that is up, not loopback/bridge/
  veth-without-route/IPoIB, and has a global-unicast route
  (`pkg/datapath/linux/devices_controller.go:555-610,614-714`). `wt0` is an up
  point-to-point/tun/wireguard device with a global-unicast overlay address and
  route, so it should be selected.
- `devices_controller` and `nodeAddressController` publish the selected device
  and its addresses (`pkg/datapath/tables/device.go:191-199`;
  `pkg/datapath/tables/node_address.go:295-311,454-469`); the orchestrator
  watches selected devices and reinitializes the datapath when they change
  (`pkg/datapath/orchestrator/localnodeconfig.go:97-101`;
  `pkg/datapath/orchestrator/orchestrator.go:221-262`).
- `hostips-sync` adds local node addresses as `HOST_ID` in ipcache
  (`daemon/cmd/hostips-sync.go:143-154,182-207`), and Cilium's hostPort
  wildcard lookup requires the destination address to be `HOST_ID`
  (`bpf/lib/lb.h:1897-1954`). The overlay address on `wt0` is a local node
  address once selected, so hostPort DNAT can match.
- The local-backend hostPort path DNATs the destination
  (`lb4_dnat_request`, `bpf/lib/nodeport.h:2644-2646`) and returns the packet
  without applying SNAT (`bpf/lib/nodeport.h:2655-2709`).
  So Traefik and pod-level NetworkPolicies should see the **peer's NetBird
  overlay IP** `<peer-netbird-ip>` as the source, not the node's LAN IP.

**What existing policy plumbing expects.** The chart's `ingressPluginsCIDR`
is a single CIDR describing where entry traffic reaches Traefik
(`charts/naslos/values.yaml:1088-1120`), rendered as one `ipBlock` in
`charts/naslos/templates/networkpolicy.yaml:146-178`. The installer and VM
overlays currently set `publicIngressCIDR: 0.0.0.0/0`
(`charts/naslos/values-vm.yaml:239-243`,
`charts/naslos/values-installer.yaml:169-176`), so a peer's `<peer-netbird-ip>`
is admitted at the Traefik NetworkPolicy layer in those profiles (subject to
the live result below). A LAN-only profile without `publicIngressCIDR` would
drop it until N3 adds the NetBird CIDR (N3 now renders the NetBird range into
that policy and the dashboard route allowlist). For per-app Local/Private
exposure, N3 also makes `EXPOSURE_LOCAL_ONLY_CIDR` a comma-separated list and
renders `ipAllowList.sourceRange` as an array; N4 reuses that plumbing for
Private app routes.

**What must be measured live (drill 4):**

1. From a NetBird peer, request the dashboard/app via the node's NetBird IP
   (Host header or `--resolve`). Confirm it reaches Traefik (not timeout).
2. Confirm Cilium selected `wt0` and attached the datapath (logs show
   `Devices changed` including `wt0`; `cilium-dbg` state shows it selected).
3. Capture on `wt0` and at the pod/Traefik side; confirm the source seen by
   Traefik/NetworkPolicy is `<peer-netbird-ip>` and that `ipAllowList` and
   `NetworkPolicy` behave accordingly. If Cilium turns out to SNAT hostPort
   traffic to the node IP, the source seen would instead be the node/LAN
   address; the drill decides before the N3/N4 allowlists are finalized live (code is in place).
4. Confirm hostPort 443 remains reachable when `wt0` appears **after** Cilium
   was already running (the N2 connect case), not only when NetBird starts at
   boot.

The 2026-12-27 scratch drill partially verified this: Cilium selected `wt0`,
the hostPort 443 mapping is present, and a node-local request to the overlay IP
answered `302` (bare IP `404`). The peer source-IP capture remains
**UNVERIFIED-needs-scratch-VM** (see the live results below).

### 5. Talos API :50000 and dashboard through NetBird with a policy — PARTIAL (2026-12-27 drill: the Talos API mTLS endpoint answers on the NetBird IP; a second peer and the NetBird policy were not exercised)

**Policy can express it.** NetBird policies are allow-only, group-based and
can restrict protocol/ports and direction; a unidirectional policy source
group → `naslos` destination group on TCP 443 permits the dashboard (through
Traefik), and a second policy (or the same policy with port list) on TCP 50000
permits the Talos API. The data plane is stateful for established replies. See
NetBird [Understanding Groups and Access
Policies](https://docs.netbird.io/manage/access-control) and [Managing Network
Access](https://docs.netbird.io/manage/access-control/manage-network-access).

**Why it should work at OS level.** The extension runs as a Talos system
service in the host network namespace, independent of Kubernetes pods/Traefik/
the API (D6; `netbird.yaml` mounts and `services/extension.go:229-239`, plus
`DependsOn` only `cri`/network readiness, not kubelet/API). A peer policy
allowing TCP 50000 reaches the node's NetBird IP on the host, so the Talos API
must answer even when kube-apiserver/Traefik are down.

**Gaps/assumptions the drill and N3 must cover:**

1. **Talos API server certificate SANs.** Talos `v1.14.7` should add the
   NetBird overlay IP automatically: `AddressStatusController` publishes every
   netlink address including `wt0`
   (`internal/app/machined/pkg/controllers/network/address_status.go:51,91-121`);
   `NodeAddressController` accumulates them, the k8s filter excludes only
   pod/service CIDRs
   (`internal/app/machined/pkg/controllers/k8s/address_filter.go:111-117`);
   `APICertSANsController` appends `nodeAddresses.IPs()` to the Talos API
   CertSAN
   (`internal/app/machined/pkg/controllers/secrets/api_cert_sans.go:50-53,117-134`);
   and `APIController` watches `secrets.CertSAN` and regenerates the API
   server cert
   (`internal/app/machined/pkg/controllers/secrets/api.go:158-159,245,292-324`).
   So `talosctl -e <node-netbird-ip>` should verify without any
   `machine.certSANs` patch; the drill records the live cert reload once `wt0`
   appears. Only `<nas-domain>` (unless it is the node hostname/FQDN) needs
   `machine.certSANs` via the existing guarded patch path; the ACME wildcard
   certificate covers Traefik only, not the Talos API certificate.
2. **Dashboard-by-IP fallback (D8, no managed domain).** At N0 all dashboard/API/portal
   IngressRoutes matched `Host(<domain>)` only
   (`charts/naslos/templates/ingress.yaml:17,43`,
   `charts/naslos/templates/ingress-api.yaml:20,58,88,116`). A browser opening
   `https://<node-netbird-ip>/` sends `Host: <node-netbird-ip>`, which matches
   none of those rules and will 404 unless `<domain>` is itself the IP or N3
   adds a bare-IP/catch-all route (with the documented certificate/cookie
   warning). The managed-domain path (`https://<nas-domain>/` with a wildcard
   ACME cert) avoids this, subject to N3 publishing the A record.

**Other layers.** The repo configures no Talos ingress firewall
(`NetworkDefaultActionConfig`/`NetworkRuleConfig` are absent; Talos default
ingress action is accept —
<https://docs.siderolabs.com/talos/v1.14/networking/ingress-firewall>), and
Cilium `enable-host-firewall` is `false`
(`bootstrap/vm/naslos-vm.yaml:349`, `charts/naslos/values.yaml:1186`). If
the Talos ingress firewall is enabled later (the always-allowed interfaces are
only `lo`, `siderolink` and `kubespan`, so `wt0` is not exempt), add a
`NetworkRuleConfig` allowing the NetBird CIDR to TCP 50000 (and 443); if Cilium host firewall is enabled,
include the NetBird CIDR in the host firewall allow rules (`hostFirewallAdminCIDR`
for 50000 and the public/443 rule) — `charts/naslos/templates/networkpolicy.yaml:927-1010`.

**Scratch-VM drill 5** must test, from a NetBird peer: (a) policy absent →
timeout, (b) policy present → dashboard at `<nas-domain>`/overlay IP, (c) Talos
API via overlay IP and via `<nas-domain>` with the admin talosconfig, including
the certificate SAN result and a re-test after adding the SAN, (d) a second
peer/group without the policy is refused, and (e) the API still works with
Traefik/kube-apiserver stopped on the scratch VM.

### 6. Enrolment state under `/var` and removing `NB_SETUP_KEY` — PROVEN (live drill 2026-12-27)

**Persistence locations.** The `siderolabs/netbird` `v1.14.7` manifest
(`network/netbird/netbird.yaml:15-50`) sets:

- `NB_CONFIG=/var/lib/netbird/config.json` (bind-mount `/var/lib/netbird`)
- `NB_DAEMON_ADDR=unix:///var/run/netbird/netbird.sock` (bind-mount
  `/var/run/netbird`, `HOME=/var/run/netbird`)
- `NB_LOG_FILE=console,/var/log/netbird/client.log` (bind-mount
  `/var/log/netbird`)
- `NB_DISABLE_PROFILES=true` (present in the manifest, but see below)

In NetBird `v0.82.0`, `NB_DISABLE_PROFILES` is **not honored** by
`netbird up --foreground-mode`: `--disable-profiles` exists only on
`netbird service` (`client/cmd/service.go:82`), and the `NB_*` environment
mapper only sets flags that exist on the invoked command
(`client/cmd/root.go:251-271`); no code reads `NB_DISABLE_PROFILES` on the
`up` path. The persistence paths are still under `/var/lib/netbird/`:
`NB_CONFIG` maps to the `--config` flag (`root.go:171`, deprecated on `up` but
still read at `client/cmd/up.go:88,199-200,248`) and overrides
`profilemanager`'s default path/directory
(`client/internal/profilemanager/service.go:67-86,124-129`); profiles default
to the `default` active profile, so state resolves to
`/var/lib/netbird/state.json` (`service.go:86,456-488`), and
`/var/lib/netbird/active_profile.json` may also exist (`service.go:86`). The
config JSON holds the peer's WireGuard private key (`PrivateKey`), SSH key
(`SSHKey`), pre-shared key (`PreSharedKey`) and management URL
(`client/internal/profilemanager/config.go:108-121,151-152,445-507`). Setup
keys are not stored in the config file ([NetBird bootstrap
docs](https://docs.netbird.io/manage/peers/bootstrap-via-config-file);
NetBird source `client/cmd/up.go:223-257`). `/var` on Talos is backed by the
`EPHEMERAL` partition, which survives normal reboots and Talos upgrades and is
wiped only by a reset/wipe ([Talos
architecture](https://docs.siderolabs.com/talos/v1.14/learn-more/architecture)).

**Can `NB_SETUP_KEY` be removed after enrolment? Yes, for a still-registered
peer.** NetBird `up` reads `NB_SETUP_KEY` through the `setup-key` flag/env
mapping (`client/cmd/root.go:164,250-275`) and `foregroundLogin` first asks
`IsLoginRequired`; then calls `Login(setupKey="")` (`client/cmd/login.go:389-415`).
`Auth.Login` only calls `registerPeer` when the management server says
registration is required; an already-registered peer logs in with its persisted
private key and does not need the key (`client/internal/auth/auth.go:190-244,334-353`).
**Replacement, not a strategic merge.** Talos strategic merge concatenates
slices unless the field carries `merge:"replace"`
(`pkg/machinery/config/merge/merge.go:23,97-116`), and
`ServiceConfigV1Alpha1.ServiceEnvironment` has no such tag
(`pkg/machinery/config/types/runtime/extensions/service_config.go:58-61`).
Omitting `NB_SETUP_KEY` in a merge patch therefore leaves the old entry in
place and repeated appends duplicate entries. Removing the key requires
replacing the document: one patch containing a `$patch: delete` selector
document for the existing `ExtensionServiceConfig` `name: netbird`, followed
by a fresh `ExtensionServiceConfig` for `netbird` with a non-empty
`environment` (validation requires config files or environment,
`service_config.go:131-144`), for example `NB_LOG_LEVEL=info` (recognized via
`--log-level` / `NB_LOG_LEVEL`, `client/cmd/root.go:162,263-270`), plus
`NB_MANAGEMENT_URL` for self-hosted management. Two sequential patches (delete
then add) or a full `apply-config` also work. This restarts `ext-netbird`; the
service reads the persisted `/var/lib/netbird/config.json` and reconnects with
the same NetBird identity and IP.

**Caveat:** if the peer was deleted/expired on the management server or the
login requires SSO re-authentication, an empty setup key cannot register it
headlessly; `foregroundLogin` would attempt an interactive SSO flow
(`client/cmd/login.go:401-408`). N2 must detect the failed/needs-login state
and ask for a fresh setup key. Also, `NB_SETUP_KEY` is a credential while
present in the Talos machine config; treat it accordingly and remove it after
enrolment.

**Deleting the whole `ExtensionServiceConfig`** is different from removing the
key entry: as noted in finding 2, the extension service's `configuration`
condition requires `ExtensionServiceConfigStatus`, so removing the document
stops the client process (the management server may show the peer offline
until its retention timeout). This is the correct "Disconnect" lever, but the
UI must describe it as local disconnect, not server-side peer deletion.

**Scratch-VM confirmation (drill 6):** apply with key, verify `wt0` and peer
connect, replace the document without `NB_SETUP_KEY` (delete + fresh non-empty
environment), confirm the machine config `NB_SETUP_KEY` count is 0 and the
service restarts without node reboot, reboot and confirm reconnection with the
same NetBird IP; then test deleting the peer in the dashboard and confirm
headless re-enrol fails without a key.

### 7. API status read path: `ext-netbird` and `wt0` address — PROVEN (live drill 2026-12-27)

The API already mounts the admin talosconfig and shells out via `talosctl`
(`charts/naslos/templates/api-deployment.yaml:259-267`,
`rust/api/src/talos.rs:789-808,113-128`). No new client library is needed.

**Service state.** Talos `v1.14.7` exposes running service state as resource
`Services.v1alpha1.talos.dev` (alias `svc`) with spec
`{running, healthy, unknown}` (`pkg/machinery/resources/v1alpha1/service.go:16-63`).
The controller creates the resource when the service enters `RUNNING` and
destroys it on other service events
(`internal/app/machined/pkg/controllers/v1alpha1/service.go:72-92`). Extension
service IDs are `ext-` + manifest `name` (`services/extension.go:50-52`), so
NetBird is `ext-netbird`.

- Read with a new helper analogous to `links()`/`addresses()`:
  `talosctl get svc -o json` (or `talosctl get services -o json`; the resource
  definition's alias is `svc`), find `metadata.id == "ext-netbird"`.
- Present = service is running (`spec.running`, `spec.healthy`,
  `spec.unknown`). Absent = not running / waiting for config or stopped.
- `talosctl service ext-netbird status` is also available for the drill
  (`website/content/v1.14/reference/cli.md:3291-3303`), but the JSON resource is
  the stable API parse.
- For config-applied state, `talosctl get extensionserviceconfigstatuses -o
  json` (type `ExtensionServiceConfigStatuses.runtime.talos.dev`, ID `netbird`,
  `spec.specVersion`) shows the rendered config version; for installed
  extension presence, `talosctl get extensions -o json` lists the `netbird`
  layer (`pkg/machinery/resources/runtime/extension_status.go:17-54`).

**`wt0` address.** `talosctl get addresses -o json` returns
`AddressStatuses.net.talos.dev` values whose spec carries
`address` (a `netip.Prefix`), `linkName`, `family`, `scope`, etc.
(`pkg/machinery/resources/network/address_status.go:19-111`). The API already
has `TalosClient::addresses()` (`rust/api/src/talos.rs:493-497`) and
`addresses_by_link()` (`talos.rs:1073-1100`) which parses `spec.linkName` and
`spec.address`, drops loopback/link-local, and prefers IPv4; it can read
`addresses_by_link(&talos.addresses().await?)` and take `"wt0"`. That gives the
bare NetBird IP; if the prefix length is wanted, parse `spec.address` directly
from the same JSON.

**Status semantics without a NetBird API token (D8 does not require one; no
token is in scope).** `connected` cannot be queried from NetBird Management
without a token. The API can report `running` from `svc/ext-netbird`, `netbirdIp` from
`wt0`, and derive "connected" as service running plus a valid global `wt0`
address, plus its own last-success timestamp; `last-seen` can be updated by the
status poll/apply. For richer state, read `ext-netbird` logs
(`talosctl read /var/log/netbird/client.log`) only for diagnostics, never for
credentials.

**Scratch-VM drill 7** records the actual JSON shapes/IDs so N2 can pin tests
to them.

## Implications for N1–N6

### N1 — schematic and installer lockstep

**Landed (2026-12-27):** Talos pin `v1.14.8`, schematic
`e9b08940bd0f10cfa3737d241ae24887f63a018a0ec11a13319c0a806b510c21`; the
bullet list below is the N0 plan and its old pin references are historical.
**Updated (2026-12-31, 0.9.1):** Talos pin `v1.15.0` with the same schematic
(`zfs 2.4.5-v1.15.0`, `netbird 0.85.0`) and the `metal-installer` image path;
the `EtcdMemberConfig` document replaces `cluster.etcd` in both patches.

- Add `siderolabs/netbird` to `bootstrap/schematic/naslos.yaml`; new ID
  **`e9b08940bd0f10cfa3737d241ae24887f63a018a0ec11a13319c0a806b510c21`**.
- Update every pin in the same change: `scripts/build-install-pack.sh:53-61`,
  `rust/api/Dockerfile:32-37` (`v1.14.7` / `TALOSCTL_VERSION`),
  `bootstrap/vm/naslos-vm.yaml:41-47,59`,
  `bootstrap/installer/naslos-installer.yaml.tmpl:52`,
  `charts/naslos/values-vm.yaml:275-277`,
  `docs/installer-contract.md:256-260,287-288`, `docs/bootstrap.md:45-50`,
  `docs/deployment.md:492`, the `v1.14.7` references in
  `docs/gpu.md:6,122-133,197,447,851,898,903-906`, the historical ID in this
  document, and any other schematic references. `scripts/audit.sh` runs
  `scripts/check-system-pins.sh:12,20-36` (TALOS_VERSION == talosctl) and the
  pack gates; the installer `X.Y.Z` lockstep is the AGENTS.md release rule
  (not `check-release-version.sh`).
- **Pair with a Talos patch bump** (`v1.14.7` → `v1.14.8`) because finding 3
  shows the web upgrader will not install a new schematic at the same version.
  If the project prefers to keep `v1.14.7`, N1 must change the upgrader's
  `check_order` and `ops.rs::talos` to explicitly install the new schematic
  with `talosctl upgrade --image ...:<same-version>` and handle rollback on the
  retry path; that is more risk than a patch bump.
- The extension is inert until configured (`depends: configuration: true`), so
  existing nodes can boot the new schematic before N2 ships.
- `CREDITS.md`: add the `siderolabs/netbird` system extension (the
  `siderolabs/extensions` repo is **MPL-2.0**) and the NetBird client it
  bundles (the NetBird client/CLI is **BSD-3-Clause**; the management/signal/
  relay/combined directories are AGPLv3 and are not redistributed by
  `siderolabs/netbird`), and bump `Last reviewed`. The installer release in
  `Naslos-Installer` must ship the same `X.Y.Z` per AGENTS.md.

**Live caveats (2026-12-27 drill):** while the extension is installed but has
no `ExtensionServiceConfig`, Talos's `startAllServices` boot task waits for
`ext-netbird` and the dashboard logs `service "ext-netbird" to be up/finished`
every 15 s (cosmetic; the node and cluster are up). Once `wt0` exists, Talos
includes it in `NodeAddresses` and a single-node etcd advertises its peer URL
on the overlay address; removing NetBird made etcd re-select the LAN IP and the
cluster stayed `Ready`; N3 later pinned the etcd/kubelet address subnets to
the LAN subnet (FR-NB-12), so the control plane does not depend on NetBird
staying up.

### N2 — enrolment API, key custody, status

**Status: implemented.** Code: [`rust/api/src/remote_access.rs`](../rust/api/src/remote_access.rs)
(guarded apply, key custody, status, alerts), handlers in
[`rust/api/src/server/remote_access.rs`](../rust/api/src/server/remote_access.rs),
settings in [`rust/api/src/node_settings.rs`](../rust/api/src/node_settings.rs),
route/RBAC wiring in [`rust/api/src/server/mod.rs`](../rust/api/src/server/mod.rs)
and [`rust/api/src/rbac.rs`](../rust/api/src/rbac.rs), tests in
[`rust/api/src/remote_access_tests.rs`](../rust/api/src/remote_access_tests.rs)
and [`rust/api/tests/netbird.rs`](../rust/api/tests/netbird.rs), and UI API
types in [`ui/src/lib/remoteAccessTypes.ts`](../ui/src/lib/remoteAccessTypes.ts).
The API serialises full-machine-config mutations with FR-NET under one shared
node-config lock (mutual `409` while either surface is pending), audits the
status GET, persists per-stage cleanup completion (replace/purge/settings) so
completed stages are never re-applied, retries with bounded exponential
backoff (2–120 s, cap 8) and enters a terminal `failed` state that raises
`remote_access_cleanup_failed`, stops blocking FR-NET, and remains clearable
via DELETE (which force-clears only a terminal Failed record; failed rollbacks
preserve an existing retryable record's target, stage flags and attempt
budget). The settle window derives the alert baseline from the live
observation atomically with completion, ignores stale status samples and keeps
the baseline unchanged when the live read fails. The
setup key and key-bearing patch string are volatile-wiped with a drop guard
and compiler fence, `PrivateTempFile` zero-fills the patch file before unlink
on success and write-error paths (logging wipe failures), and a pre-existing
`NB_SETUP_KEY` is stripped semantically from snapshots (only the netbird
document is rewritten, while other documents and `---`/`...` markers — with
trailing comments/spaces, CRLF and final-newline style — stay byte-for-byte;
escaped key names removed, unrelated prefixes kept; unsanitizable snapshots
quarantined with stage flags/attempts reset). The
scratch-VM drill is still the coordinator's post-review step; the UI page
landed in N5 below.

- Apply `ExtensionServiceConfig` through the existing
  `TalosClient::patch_config` path using the guarded `--mode=try`/`no-reboot`
  and watchdog pattern of FR-NET (`network/changes.rs`). Config apply restarts
  `ext-netbird` without a reboot; deleting the document stops it. Write the
  first key-bearing patch 0600, never pass the key on argv, delete the patch
  file right after apply, and never write or print
  `/var/lib/netbird/config.json`. To change or drop `NB_SETUP_KEY`, replace the
  document (one patch: delete-selector document for `name: netbird`, then a
  fresh document with a non-empty environment such as `NB_LOG_LEVEL=info`, plus
  `NB_MANAGEMENT_URL` for self-hosted); a strategic merge concatenates
  `environment` slices and cannot remove or de-duplicate an entry (finding 6).
- Store the setup key in a Secret named `naslos-netbird-setup` in the
  `naslos-keys` namespace (key-custody namespace,
  `datasetEncryption.keysNamespace`) with data field `setupKey` (camelCase as
  on the `naslos-cloud-cred-*` Secrets). Never return/log it and scope it:
  one-off/limited-use setup key with auto-assigned group `naslos`.
  Purge/rotate the Secret when no longer needed. If the peer is later
  removed/expired on the management server, the UI must ask for a fresh key
  (finding 6).
- Default management URL is NetBird Cloud (`https://api.netbird.io:443`,
  `client/internal/profilemanager/config.go:35-36`); for a custom URL, set
  `NB_MANAGEMENT_URL` with the D7 validation (https only, SSRF guard).
  `NB_ADMIN_URL` is a deprecated no-op in `v0.82.0`
  (`client/cmd/root.go:160-161`), so do not require or send it. No
  management/signal/relay server is hosted by Naslos.
- Add `<nas-domain>` to Talos `machine.certSANs` through the existing guarded
  certSAN patch path (only when not already covered by the node hostname/FQDN)
  so the Talos API mTLS verifies by DNS name; the overlay IP is auto-added to
  the API CertSAN from `NodeAddresses` (finding 5), verify live. Do the certSAN
  patch after/during enrolment and include it in the revert snapshot.
- Read status with a new `TalosClient::services()` helper
  (`talosctl get svc -o json`) for `metadata.id == "ext-netbird"`, plus the
  existing `addresses()`/`addresses_by_link()` for `wt0` (finding 7). Report
  service state + IP + last apply/poll; do not claim management-plane peer
  deletion (D8 does not require a NetBird API token; none is stored).

### N3 — admin dashboard over NetBird

**Status: implemented.** The management record, routes/allowlist, no-domain
rescue path and Talos address pinning are in place:

- **Management DNS:** `rust/api/src/dnsrecords.rs` adds A-record support to the
  existing OVH/Cloudflare provider clients and a `ManagementDns` reconciler
  that reuses FR-DNS-09 ownership/adoption (matching A adopted, other records
  left untouched and reported as errors). `rust/api/src/remote_access.rs`
  publishes `nas.<domain>` A → NetBird IPv4 only while enabled+connected with a
  managed (`ovh`/`cloudflare`) domain, updates on IP/domain change, and removes
  the owned record on disconnect, disable/DELETE or domain removal (domain
  hooks in `rust/api/src/server/domains.rs`). Ownership/error state is
  persisted in `REMOTE_ACCESS_STATE` and exposed as `managementDns` on
  `GET /api/remote-access/netbird` (validated by tests in
  `remote_access_tests.rs` and `dnsrecords.rs`).
- **Routes/allowlist:** `rust/api/src/routing.rs` (`render_remote_dashboard`)
  renders the `nas.<domain>` UI/API/Authelia/redirect IngressRoutes in the
  platform apps namespace with cross-namespace Services/middlewares, the
  domain wildcard TLS Secret, and an `ipAllowList.sourceRange` of LAN CIDRs
  (`ingressPluginsCIDR`) + NetBird CIDRs (`netbirdCIDR`, default
  `100.64.0.0/10`, CGNAT and not public). `/api/metrics`, `/traefik` and
  `/mcp` are deliberately excluded from the remote host. Authelia's
  per-domain cookie (`<domain>`) and wildcard rule (`*.<domain>`) cover
  `nas.<domain>` for both the primary and promoted SSO domains, with a
  `group:naslos_admins` `two_factor` rule ahead of every `one_factor`
  catch-all (including promoted apexes and app subdomains); the portal
  Service uses `AUTHELIA_NAMESPACE` (tested in `rust/api/src/authelia.rs`).
  The chart accepts scalar-or-list CIDR values for `nodeCIDR`,
  `ingressPluginsCIDR`, `publicIngressCIDR`, `nfsClientCIDR`,
  `apps.localOnlyCIDR` and `netbirdCIDR`, and admits the NetBird range in
  Traefik's NetworkPolicy (and the optional host firewall 443/50000).
- **No managed domain (D8):** the API renders a raw-IP route
  (`Host(<netbird-ip>)`, NetBird CIDR allowlist only, default TLS certificate)
  while connected; `dashboardUrl`/`rescueDashboardUrl` report the raw IP; the
  Easy Home remote-access card explains why no DNS name can be published and
  offers the raw-IP dashboard and Talos API (`<netbird-ip>:50000`) rescue
  access. The current NetBird IP is also wired into Authelia's runtime
  fragments as an exact-host session cookie and admin-two-factor/one-factor
  rules (no wildcard), so the raw-IP dashboard can complete login; only the
  certificate warning is accepted.
- **Control-plane safety:** `bootstrap/vm/naslos-vm.yaml` and
  `bootstrap/installer/naslos-installer.yaml.tmpl` pin etcd
  `advertisedSubnets` and `listenSubnets` on an `EtcdMemberConfig` document
  (required by Talos v1.15, which rejects a legacy `cluster.etcd` block) to the
  LAN subnet in addition to the existing kubelet `nodeIP.validSubnets`;
  `scripts/audit.sh` asserts both files keep them, so `wt0` is never advertised
  as an etcd peer address and a later disconnect does not force an address
  re-pick.
- **Spec:** FR-NB-09 (management A record), FR-NB-10 (routes/allowlist/cookie),
  FR-NB-11 (no-domain rescue) and FR-NB-12 (Talos address pinning) in
  `docs/spec.md`; N4 builds Private app exposure on the same list-capable
  routing/DNS plumbing (now implemented, see below). Review hardening adds: admin `two_factor` before every
  `one_factor` rule, read-only GET status with all reconciles/domain
  changes/DELETE cleanup serialized under one lock, provider/credential
  change cleanup before overwrite (abort 502 on failure), bounded out-of-band
  DNS re-verification, shared-domain certSAN reconciliation after enrolment,
  `/api/metrics` exclusion on the remote host, admin-gated Easy Home card,
  persisted DNS provider/credential identity with config-import cleanup and a
  legacy-mismatch repair path, refresh-failure ownership preservation,
  validation-before-cleanup for rejected domain updates, same-provider
  credential rotation cleanup, retrying raw-IP Authelia sync with status
  errors, non-claiming certSAN ownership with bounded re-verification,
  reconcile/watchdog lock ordering, safe-filtered persisted DNS provider
  identity with rollback on post-cleanup Secret/store failures, retried
  pending zone refreshes, persistent raw-IP Authelia sync state across
  restarts, and ordering assertions in the rotation/provider-change tests.

**Live caveats from the 2026-12-27 drill:** pin etcd/kubelet address subnets
(LAN CIDR) so the control plane does not advertise on `wt0`; `svc ext-netbird`
reports `healthy: false` while `Running`, so status reads must use `running`
and the `wt0` address; the unconfigured-extension dashboard warning disappears
once N2 applies a config.

- CIDRs to allow: the account's actual NetBird IPv4 `/16` is a random block in
  `100.64.0.0/10`; allowing the whole `100.64.0.0/10` is safe (CGNAT, not
  public) and covers account network-range changes. If the account has a
  custom network range or IPv6 range, include those CIDRs too. Keep LAN CIDR
  for local clients.
- Pre-N3 finding (now resolved): the chart's `networkPolicy.nodeCIDR`,
  `ingressPluginsCIDR`, `publicIngressCIDR`, `nfsClientCIDR` and
  `apps.localOnlyCIDR` were single strings. N3 makes all of them (plus
  `networkPolicy.netbirdCIDR`) scalar-or-list, renders every entry into
  NetworkPolicy `ipBlock`s/sourceRange arrays, adds a dedicated `netbirdCIDR`
  (default `100.64.0.0/10`) admitted on the LAN-only profile, and feeds LAN +
  NetBird CIDRs into the remote route allowlists (FR-NB-10/11).
- Publish `nas.<domain>` as an A record to `<node-netbird-ip>` via the existing
  managed DNS providers (D8), reconciling when `wt0` changes (re-enrolment or
  account range change). Never publish a public record for a Private app.
- Without a managed domain, N3 renders a raw-IP dashboard route
  (`Host(<netbird-ip>)`) with the certificate warning accepted; the connected
  IP is also wired into Authelia's exact-host session cookie and rules (no
  wildcard), so raw-IP login works (FR-NB-11).
- Keep the Talos `<nas-domain>` certSAN patch (the overlay IP is auto-SAN;
  verify on scratch) and the firewall notes from finding 5: the optional
  Cilium host firewall admits the NetBird CIDR on 443/50000, and a future
  Talos ingress firewall needs a matching `NetworkRuleConfig` (also noted in
  [user-guide.md](user-guide.md#remote-access-netbird)).

### N4 — Private app exposure

**Status: implemented** (FR-NB-13…16). Code:
[`rust/api/src/apps.rs`](../rust/api/src/apps.rs) (`ExposureLevel`,
`RemoteExposure`, migration and `GET|PUT /api/apps/{name}/exposure`),
[`rust/api/src/dnsrecords.rs`](../rust/api/src/dnsrecords.rs)
(`reconcile_private` / `reconcile_public` / `reconcile_no_record`),
[`rust/api/src/routing.rs`](../rust/api/src/routing.rs) (Private hosts and
LAN+NetBird `sourceRange`), [`rust/api/src/remote_access.rs`](../rust/api/src/remote_access.rs)
(`remote_exposure_context` hook on connect/disconnect/IP/domain changes) and
[`ui/src/lib/easy/exposure.ts`](../ui/src/lib/easy/exposure.ts) (seam enabled
by the catalog/API `levels` capability). The Rust matrix is in
`dnsrecords::private_exposure_tests`, `routing::private_exposure_routing_tests`
and `apps::exposure_level_tests`; `scripts/audit.sh` has
`check_private_exposure_no_public_record` as the leak guard.

- `exposure.level: local|private|public` is stored on every app; legacy
  records without it migrate on load (local-only → Local, public exposure/
  public DNS record → Public) without losing `localOnly`. Local/Public keep
  the legacy flags derived; catalog and app exposure responses report
  `levels: ["local","private","public"]` and Private requires TLS (auth+TLS
  both off stays Local).
- Private publishes ONLY `<subdomain>.<selected-managed-domain>` as an **A**
  record to the connected NetBird IPv4 through the managed DNS provider
  (D8); never a public CNAME/record in any state. The record is published only
  while remote access is enabled and connected with a NetBird IP and managed
  domain, adopted/conflict-checked per FR-DNS-09, updated on IP change,
  deleted on disconnect/disable/level/domain change, and preserved across an
  API restart before the first live observation. The old owned identity
  (provider/zone/recordId/credentials) is saved and a failed cleanup is queued
  in `pendingCleanup` (retried on the catalog cadence). A different-hostname
  rename/domain move creates the new record before deleting the old one; a
  same-name type change deletes the old owned record first. Domain-scoped
  cleanup removes only records on that domain (preserving a live record or
  adopted identity on another domain) and runs before a domain's
  provider/credential rotation overwrites the Secret; owned-cleanup,
  managed-record, domain-DELETE `certs.delete` and store-delete failures
  abort 502/500 (domain-delete cert/store aborts re-apply the
  Certificate/Issuer), a credentials write fails 400, a PUT certificate-apply
  failure is stored in `lastError` (request succeeds), config import appends a
  warning and marks a failed domain in its HTTP 200 report. Every abort/rollback
  re-reconciles the removed app records with the old credentials, while a
  successful rotation re-creates Private A records including apps whose base
  domain differs from the managed domain, gated through the same conflict and
  route-validation withholding flow (conflicting/validation-failing apps stay
  cleared).
- The Private route keeps the existing local hostname for LAN clients and
  adds `<subdomain>.<selected-managed-domain>` (or one combined route when
  they are equal) whose `ipAllowList.sourceRange` is
  `[LAN CIDRs, NetBird CIDRs]` — N3's list-capable `EXPOSURE_LOCAL_ONLY_CIDR`
  and `networkPolicy.netbirdCIDR` (default `100.64.0.0/10`). Distinct hosts
  are separate per-host IngressRoutes (`<name>` and `<name>.private`) each
  using the wildcard TLS Secret for that host's own domain and a per-domain
  forwardAuth `authelia_url`; authenticated Private requires the managed
  domain to be in the SSO domain list. Validation/render failures withdraw the
  existing routes; locked/unknown-dataset withdrawal withdraws the route only
  (lock check first). Once remote-access state has been observed (`known`),
  it still deletes/queues an owned Private A when no record is desired
  (disconnect/disable/no managed domain) and retries pending cleanup/refresh
  without publishing while connected; before the first observation
  (`!known`) DNS is left untouched even though the route is withdrawn; host conflict
  withdraws the route and deletes/queues the Private A record and validation
  failure withholds Private DNS; the extra
  route is removed when hosts collapse or the app leaves Private. The
  normalised Private host also takes part in app host-uniqueness checks (and
  is revalidated on managed domain changes); the `.private` separator cannot
  be a release name, so an app named `<name>-private` is never touched (a
  pre-label legacy `<name>-private` route, never released, is removed
  manually with `kubectl delete ingressroute <name>-private -n naslos-apps`). Every Private route (catch-all and protected paths)
  carries the allowlist; it refuses to render without LAN and NetBird CIDRs
  or TLS. Local keeps LAN-only; Public keeps the existing un-allowlisted
  route and CNAME path.
- Moving Local/Private/Public reconciles records, routes and allowlists
  idempotently; the remote connect/disconnect/IP/domain hook reconciles all
  Private apps through the poll cadence and is a no-op when the snapshot is
  unchanged.
- Source-IP caveat from finding 4: the actual peer source IP must be confirmed
  on the scratch VM before finalizing the allowlist; if Cilium SNATs hostPort
  traffic to the node IP, the allowlist policy behaves like a LAN client
  instead. No live drill was run for N4 (the feature is covered by unit,
  routing and mocked-UI tests); the scratch-VM drill is still the N4 live
  verification.

### N5 — UI flow

**Status: implemented.** Code:
[`ui/src/routes/remote-access/+page.svelte`](../ui/src/routes/remote-access/+page.svelte)
and the shared
[`ui/src/lib/components/RemoteAccessFlow.svelte`](../ui/src/lib/components/RemoteAccessFlow.svelte)
(behind the [`ui/src/lib/easy/remoteAccess.ts`](../ui/src/lib/easy/remoteAccess.ts)
seam), wizard step 7 in
[`ui/src/lib/components/setup/RemoteAccessStep.svelte`](../ui/src/lib/components/setup/RemoteAccessStep.svelte),
the sidebar entries ([`Sidebar.svelte`](../ui/src/lib/components/Sidebar.svelte)),
the Easy Home link ([`RemoteAccessCard.svelte`](../ui/src/lib/components/easy/RemoteAccessCard.svelte))
and the Advanced exposure selector
([`ExposureForm.svelte`](../ui/src/lib/components/ExposureForm.svelte), capability
passed from [`AppInstallModal.svelte`](../ui/src/lib/components/AppInstallModal.svelte)
and [`AppExposureModal.svelte`](../ui/src/lib/components/AppExposureModal.svelte)).
Mocked coverage: `ui/tests/remote-access.spec.ts`, plus the updated
`ui/tests/setup-wizard.spec.ts` and `ui/tests/easy-home.spec.ts`.

- **Page and access:** `/remote-access` is linked from the Easy and Advanced
  sidebar and from the Easy Home card; wizard step 7 reuses the same component
  and remains skippable/resumable. The page is admin-only: a non-admin sees an
  admin-only message and no NetBird API call is made.
- **Guided connect:** steps link to NetBird account creation
  (`https://app.netbird.io`, `https://netbird.io`), instruct a one-off or
  limited-use setup key auto-assigned to `naslos`, and show the recommended
  policy (never use the built-in `All` group; TCP 443 from trusted groups to
  `naslos`; optional TCP 50000 for admin devices only). The setup key input is
  `type="password"`, never echoed, logged or placed in a URL, and is cleared
  from component state immediately on submit. The optional management URL is
  `https://` only; `allowPrivateManagementUrl` is sent only when the operator
  explicitly checks the private-network opt-in.
- **Immediate connect and status:** Connect is immediate (service restart, no
  reboot). After `PUT`, the UI shows a pending state, polls `GET` until
  `connected`/`netbirdIp` appears, and never asks for a reboot. Status shows
  connected/disconnected/not set up, the NetBird IP, service state,
  `lastApply`/`lastPoll`, the managed `https://nas.<domain>` dashboard URL, or
  the raw-IP rescue URL plus Talos API `<netbird-ip>:50000` with the D8
  certificate-warning caveat when no managed domain exists. Management DNS,
  route, certSAN and Authelia errors, `setupKeyPending` and `cleanupFailed`
  are surfaced. Connected state and live fields require `enabled` (stale
  `connected`/`netbirdIp` during DELETE teardown renders Not set up with the
  Connect form); a connected node with `setupKeyPending` keeps its bounded
  poll until the banner clears. Disconnect (`DELETE`) requires confirmation
  and states that server-side peer removal needs a NetBird API token, which
  Naslos does not store; any node with `cleanupFailed` (enabled or disabled)
  or a disabled node with `setupKeyPending` exposes **Clear cleanup**, which
  confirms and calls the idempotent DELETE to clear a terminal Failed cleanup
  record (the documented 409 escape). A terminal `cleanupFailed` status stops
  or avoids polling and does not show the Connecting… state. The notes explain
  that the key is removed after enrolment and is requested again only if the
  peer/login is invalidated.
- **Devices and exposure:** connected status shows "Add a phone or laptop"
  with the official client download link and the raw-IP/rescue caveat for
  nodes without a managed domain. The Advanced install/configure exposure
  selector uses the Easy labels ("Only at home", "Home + my devices", "Anyone
  on the Internet"), is gated by the catalog/app `levels` capability, and
  disables Private with clear guidance when Remote access is not connected, no
  managed domain exists, or TLS is off; turning TLS off with Private selected
  falls back to Only at home (Local) so no invalid Private-without-TLS payload
  is submitted. The Easy D9 picker keeps its existing API-level mapping.

### N6 — docs and spec

**Status: implemented.** The roadmap's N6 documentation and specification
reconciliation:

- **Spec requirements** — key custody and no plaintext echo across API, argv,
  env, logs/audit/errors/settings and UI (FR-NB-02/03/05/17), DNS
  ownership rules (FR-NB-09 with FR-DNS-09), Private never published publicly
  (FR-NB-14 plus the audit guard) and the raw-IP/Talos API rescue path
  (FR-NB-11). Their tests are named in the §7 acceptance matrix.
- **Policy** — the recommended dedicated-`naslos`-group policy (never `All`;
  TCP 443 to `naslos`, optional TCP 50000 admin-only) is recorded below and in
  the [user manual](user-guide.md#remote-access-netbird).
- **Installer contract** — §1.2/§2/§7.6 record that the schematic and
  `networkPolicy.netbirdCIDR` are pack-owned, while remote-access settings are
  API-owned `nodeSettings` and the one-off setup key lives in the
  `naslos-netbird-setup` Secret in `naslos-keys` until enrolment purges it.
- **README, docs index and user manual** — indexed and updated with the N1–N6
  behaviour (including the D8 raw-IP rescue warning and key-removal note).

### Recommended NetBird access policy

- Create a dedicated group **`naslos`** for the NAS peer and auto-assign it on
  the setup key (`auto_groups`). Never use the built-in `All` group in a
  policy source or destination; remove the default all-to-all policy or replace
  it with scoped rules, because NetBird policies are allow-only and the default
  mesh otherwise lets every peer reach the NAS.
- Policy 1 (required): source = trusted user/device group → destination =
  `naslos`, protocol **TCP**, ports **443**, direction unidirectional. This
  covers the dashboard, Authelia forwardAuth, and every app route through
  Traefik (source is the peer's NetBird IP on hostPort 443; a protocol `ALL` or
  portless rule is unnecessarily broad).
- Policy 2 (optional, admin only): source = admin device group → destination =
  `naslos`, protocol **TCP**, port **50000**, unidirectional (or combine with
  Policy 1 if the same group should reach both). Keep 50000 off general user
  groups so only admins get Talos API rescue access.
- Do not allow UDP/ICMP/other ports unless a specific need is proven; policy
  replies are stateful. NetBird policy docs:
  <https://docs.netbird.io/manage/access-control> and
  <https://docs.netbird.io/manage/access-control/manage-network-access>.

## Scratch VM drill plan

**Executor:** coordinator only, on the provided local QEMU scratch VM. Do not
run any of these against the production node.

**Scratch VM facts:** local QEMU, 4 vCPU / 8 GiB, Talos `v1.14.7`, current
(ZFS-only) schematic from the 0.7.89 install pack, `installer` profile, three
empty 20 GiB data disks (untouched by these drills). Because the VM boots the
old schematic, Phase 1 installs the NetBird-enabled schematic on the scratch
VM first.

**Placeholders and variables:** `<scratch-talosconfig>`, `<scratch-kubeconfig>`,
`<scratch-ip>`, `<scratch-domain>` (the Host matched by the scratch VM's
`naslos-ui` IngressRoute), `<netbird-setup-key>`,
`<netbird-management-url>` (self-hosted only; omit for NetBird Cloud),
`<netbird-peer>` (a second device with the NetBird client),
`<peer-netbird-ip>`. Never paste a real setup key, private key or
`/var/lib/netbird/config.json` contents into the PR or shell history; enter the
key only at the `read -rs` prompt, record only minimal redacted outputs, and
remove key-bearing temporary files immediately.

**Run in a disposable child shell or script.** Do not paste these blocks into
your main terminal shell: failed checks use `exit 1`, and the blocks set
`umask`/`set -u`; either would affect or close the parent shell. Start a child
shell with `bash -u` and paste the blocks there, or save the concatenated
**linear scratch-VM blocks** — every code fence whose first line is
`# Script: yes` — as `/tmp/nb-drill.sh` and run `bash -u /tmp/nb-drill.sh`.
The included fences are the linear setup, upgrade, apply, status and
persistence checks in sections 0–3 plus the node-side linear checks in
sections 5–6 (the ingress-firewall probe and the disconnect check). Every
fence whose first line is `# Script: no` is skipped in script mode: the
conditional `v1.14.8` deviation branch, the conditional certSAN follow-up and
restore blocks, the optional/negative tests (including the OS-level
stop-kubelet test), the fresh-key block that needs a manually created key, the
interactive terminal A/B and `-it` debug blocks, and every block or status line
run on `<netbird-peer>`. Keep `/tmp/nb-drill.sh` outside `/tmp/nb-drills`,
which is scanned for the literal placeholder. `exit 1` then ends only the
drill, and the shared variables (`TC`, `K`, `DOMAIN`, `NB_SETUP_KEY`, `NB_IP`,
`WT0_PREFIX`) persist across included blocks inside that child shell/script.
All failure guards below use `exit 1` for this reason.

**Secret hygiene rules for this plan:**

- Run with `umask 077` and keep `/tmp/nb-drills` mode `700`.
- Read the setup key with `read -rs NB_SETUP_KEY`; never put it on a command
  line or in argv.
- Write key-bearing YAML with mode `0600`, and `rm -f` it immediately after
  `talosctl patch` (and again in cleanup).
- Never write `/var/lib/netbird/config.json` to disk and never print its values:
  it contains `PrivateKey`, `SSHKey`, `PreSharedKey` and the management URL.
  Pipe it directly to `jq` key/boolean projections.
- Check key absence with a `0600` pattern file passed via `grep -F -f`
  (never `grep -F "<key>"` in argv), and fail immediately if the literal
  placeholder `<netbird-setup-key>` remains in any generated file.

All commands use explicit scratch paths and variables. Do not rely on a default
kubeconfig/talosconfig (it may point elsewhere). Run inside the disposable
`bash -u` child shell/script above; `jq` queries assume the repo workstation
tooling (Python3 or `talosctl get ...` table output are fine fallbacks if `jq`
is missing).

### 0. Variables, preflight and domain

```bash
# Script: yes — linear scratch-VM setup and preflight
set -u
umask 077
mkdir -p /tmp/nb-drills
chmod 700 /tmp/nb-drills

export TALOSCONFIG=<scratch-talosconfig>
export KUBECONFIG=<scratch-kubeconfig>
export SCRATCH_IP=<scratch-ip>
export TC="talosctl --talosconfig $TALOSCONFIG -n $SCRATCH_IP"
export K="kubectl --kubeconfig $KUBECONFIG"
export NEW_SCHEMATIC=e9b08940bd0f10cfa3737d241ae24887f63a018a0ec11a13319c0a806b510c21

# Check the target is the scratch VM and the cluster is healthy.
$TC version | tee /tmp/nb-drills/version-before.txt
$K get nodes -o wide | tee /tmp/nb-drills/nodes-before.txt

# Find the Host(...) the scratch VM's Traefik routes use, then set DOMAIN.
$K -n naslos get ingressroute naslos-ui -o yaml | grep -m1 'match:'
# export DOMAIN=<scratch-domain>   # value inside Host(`...`) from the line above
export DOMAIN=<scratch-domain>

# Baseline: ZFS extension only; netbird must be absent before Phase 1.
$TC get extensions | tee /tmp/nb-drills/extensions-before.txt
$TC service ext-netbird status 2>&1 | tee /tmp/nb-drills/service-before.txt || true
```

**Pass (preflight):** server/client Talos `v1.14.7`, one `Ready` node at
`<scratch-ip>` running Kubernetes `v1.37.0`, `extensions-before.txt` has ZFS and
**no `netbird`**, and `ext-netbird` is not running. If `netbird` is already
present, skip Phase 1 and record that deviation. The three 20 GiB data disks are
not touched by any command below.

### 1. Install the NetBird-enabled schematic on the scratch VM (also tests the same-version Talos upgrade path)

The `0.7.89` scratch install has the old schematic. Install the new schematic on
this scratch VM only:

```bash
# Script: yes — linear scratch-VM upgrade to the NetBird-enabled schematic
$TC upgrade \
  --image factory.talos.dev/metal-installer/${NEW_SCHEMATIC}:v1.14.7 \
  --drain=false --wait=true --timeout 20m \
  | tee /tmp/nb-drills/upgrade-same-version.txt

# Wait for the node and Kubernetes to return.
READY=0
for i in $(seq 1 60); do
  if $TC version >/dev/null 2>&1 && $K get nodes --no-headers 2>/dev/null | grep -q ' Ready '; then
    READY=1
    break
  fi
  sleep 10
done
[ "$READY" -eq 1 ] || { echo "FAIL: scratch VM did not return Ready after upgrade"; exit 1; }
unset READY

$TC version | tee /tmp/nb-drills/version-after.txt
$K get nodes -o wide
$TC get extensions | tee /tmp/nb-drills/extensions-after.txt
$TC get addresses | tee /tmp/nb-drills/addresses-after-upgrade.txt
```

**Expected / pass:**

- `talosctl upgrade` succeeds against the same Talos `v1.14.7` (finding 3 says
  Talos preflight allows this; the web API, not `talosctl`, is the
  restriction). The VM reboots once and returns Ready. The pack's release facts
  still pin the old schematic: this manual reschematic is scratch-only and does
  not replace N1's lockstep pin updates.
- `extensions-after.txt` contains `netbird` at `0.82.0` (exact Name/Version
  formatting is recorded), ZFS remains, and no `wt0` address exists yet.

**Deviation branch:** if `talosctl upgrade` rejects the same version (record the
exact error in `/tmp/nb-drills/upgrade-same-version.txt`), run the patch-bump
variant and continue on `v1.14.8`:

```bash
# Script: no — conditional v1.14.8 deviation branch
$TC upgrade \
  --image factory.talos.dev/metal-installer/${NEW_SCHEMATIC}:v1.14.8 \
  --drain=false --wait=true --timeout 20m
```

Also check the service was created but is waiting for config (expected from
`depends: configuration: true`):

```bash
# Script: yes — linear post-upgrade check (service waits for configuration)
$TC service ext-netbird status 2>&1 | tee /tmp/nb-drills/service-after-upgrade.txt || true
$TC get svc -o json > /tmp/nb-drills/svc-before-config.json
```

**Pass:** `ext-netbird` is not running (absent from `svc`) and there is no
`wt0` until Phase 3 applies `ExtensionServiceConfig`. Record the exact status.

### 2. NetBird account, groups, policy and test peer (browser, coordinator)

Do this on the coordinator's workstation/browser (Cloud default or your
self-hosted URL), before applying the node config:

1. Create/choose the NetBird account/network. Record the account's network
   range from **Settings → Networks** (default IPv4 allocation is a `/16` in
   `100.64.0.0/10`); record it as `<account-nb-cidr>` for later comparison.
2. Create groups: `naslos` (the NAS peer), `test-clients` (allowed device(s)),
   and optionally `blocked` (negative-test device/group).
3. Replace the default all-to-all policy: **delete** the built-in policy that
   allows `All` ↔ `All`, then create only:
   - source `test-clients` → destination `naslos`, protocol **TCP**, port
     **443**, unidirectional;
   - source `test-clients` → destination `naslos`, protocol **TCP**, port
     **50000**, unidirectional.
   Confirm neither policy references the built-in `All` group and no policy
   uses protocol `ALL` or a portless rule.
4. Create a one-off/limited-use setup key with auto-assigned group `naslos`.
   Keep it in your password manager until the `read -rs` prompt in Phase 3;
   never paste it into a file or command line. For self-hosted management also
   note `<netbird-management-url>` (only `NB_MANAGEMENT_URL`; `NB_ADMIN_URL` is
   a deprecated no-op in `v0.82.0`).
5. Install the NetBird client on the second device `<netbird-peer>`, log into
   the same account, put it in `test-clients` (or create the key/assignment for
   it), and verify it is connected. Record `<peer-netbird-ip>` from
   `netbird status --detail`.

**Pass:** the account has only the two scoped `test-clients → naslos` policies,
the setup key is auto-grouped `naslos`, and `<netbird-peer>` is online with a
`100.64.0.0/10` (or configured network range) overlay IP.

### 3. Drills 2, 6 (initial part) and 7 — apply config, live restart, status, persistence, key removal

The first apply adds the `ExtensionServiceConfig` document. Enter the setup
key without echo; the key goes only into a `0600` file that is deleted right
after the patch:

```bash
# Script: yes — linear apply (prompts for the one-off setup key)
umask 077
read -rs NB_SETUP_KEY
if [ -z "${NB_SETUP_KEY:-}" ] || [ "$NB_SETUP_KEY" = "<netbird-setup-key>" ]; then
  echo "FAIL: enter the real one-off setup key (empty/placeholder rejected)"
  exit 1
fi

cat > /tmp/nb-drills/netbird-config.yaml <<EOF
apiVersion: v1alpha1
kind: ExtensionServiceConfig
name: netbird
environment:
  - NB_SETUP_KEY=$NB_SETUP_KEY
# Self-hosted only (Cloud: omit this line):
#  - NB_MANAGEMENT_URL=<netbird-management-url>
EOF
chmod 600 /tmp/nb-drills/netbird-config.yaml
if grep -RFq '<netbird-setup-key>' /tmp/nb-drills; then
  echo "FAIL: placeholder <netbird-setup-key> left in /tmp/nb-drills"
  exit 1
fi

# Confirm we are on the scratch VM and record uptime (no-reboot criterion).
$TC read /proc/uptime | tee /tmp/nb-drills/uptime-before-apply.txt

# Apply the config without reboot; the key never appears in argv or history.
$TC patch machineconfig --mode=no-reboot --patch @/tmp/nb-drills/netbird-config.yaml \
  | tee /tmp/nb-drills/apply-config.txt
rm -f /tmp/nb-drills/netbird-config.yaml

# Wait for wt0 to appear.
READY=0
for i in $(seq 1 45); do
  if ADDR=$($TC get addresses 2>/dev/null) \
     && printf '%s\n' "$ADDR" | grep -Eq '[[:space:]]wt0([[:space:]]|$)'; then
    READY=1
    break
  fi
  sleep 2
done
[ "$READY" -eq 1 ] || { echo "FAIL: wt0 did not appear after config apply"; exit 1; }
unset READY ADDR
```

**D2 status/table output:**

```bash
# Script: yes — linear status capture
ADDRJSON=$($TC get addresses -o json) || { echo "FAIL: get addresses -o json failed"; exit 1; }
printf '%s' "$ADDRJSON" > /tmp/nb-drills/addresses.json
WT0_PREFIX=$(printf '%s' "$ADDRJSON" | jq -sr '.[] | select(.spec.linkName == "wt0") | .spec.address' | grep -m1 '\.' || true)
[ -n "$WT0_PREFIX" ] || { echo "FAIL: wt0 address missing from addresses JSON"; unset ADDRJSON; exit 1; }
export WT0_PREFIX
export NB_IP=${WT0_PREFIX%/*}
echo "WT0_PREFIX=$WT0_PREFIX NB_IP=$NB_IP"
unset ADDRJSON

$TC read /proc/uptime | tee /tmp/nb-drills/uptime-after-apply.txt
$TC service ext-netbird status | tee /tmp/nb-drills/service-status.txt
$TC get svc ext-netbird -o json | tee /tmp/nb-drills/svc-ext-netbird.json
# Record the config with env VALUES redacted; never dump env/key values.
$TC get extensionserviceconfigs -o json \
  | jq -s '[.[] | {id: .metadata.id, namespace: .metadata.namespace, environment: ((.spec.environment // []) | map(split("=")[0] + "=<redacted>"))}]' \
  | tee /tmp/nb-drills/cfg-table.json
$TC get extensionserviceconfigstatuses -o json | tee /tmp/nb-drills/cfg-status.json
$TC get extensions -o json | tee /tmp/nb-drills/extensions.json
# Count only; never print the machine config or the key. Check the read status
# explicitly so a failed talosctl call cannot look like the expected count.
MC=$($TC get machineconfig v1alpha1 -o jsonpath='{.spec}') || { echo "FAIL: get machineconfig failed"; exit 1; }
S=$(printf '%s\n' "$MC" | grep -c 'NB_SETUP_KEY' || true)
echo "NB_SETUP_KEY count=$S (expected 1)"
[ "$S" -eq 1 ] || { echo "FAIL: expected one NB_SETUP_KEY in machine config"; exit 1; }
unset MC S
```

**D2 pass:** `uptime-after-apply` has a larger first number than
`uptime-before-apply` (same boot; no reboot); `ext-netbird` is running/healthy
(or healthy-unknown, record), `get svc` has `metadata.id == "ext-netbird"` with
`spec.running == true`; `wt0` has an IPv4 prefix inside `<account-nb-cidr>`
(`NB_IP` = `<node-netbird-ip>`); `extensionserviceconfigstatuses` has `netbird`
with a non-empty `specVersion`; the machine config has exactly 1
`NB_SETUP_KEY` occurrence; the NetBird dashboard shows the new NAS peer
connected, in group `naslos`, with IP `NB_IP`. **D7 pass:** capture the exact
resource JSON shapes/IDs in `/tmp/nb-drills/svc-ext-netbird.json`,
`cfg-status.json`, `addresses.json`, and `extensions.json` for N2 parser tests.

**D2 second apply — config change restarts service, no reboot, no env
concatenation:** Talos strategic merge concatenates `environment`, so replace
the document with a delete-selector doc plus a fresh non-empty environment
using a different env var (`NB_LOG_LEVEL=debug`; `NB_DISABLE_PROFILES` is not
honored by `up --foreground-mode` and adding it again would concatenate):

```bash
# Script: yes — linear second apply (replacement; no env concatenation)
umask 077
cat > /tmp/nb-drills/netbird-config-change.yaml <<EOF
apiVersion: v1alpha1
kind: ExtensionServiceConfig
name: netbird
\$patch: delete
---
apiVersion: v1alpha1
kind: ExtensionServiceConfig
name: netbird
environment:
  - NB_SETUP_KEY=$NB_SETUP_KEY
  - NB_LOG_LEVEL=debug
# Self-hosted only:
#  - NB_MANAGEMENT_URL=<netbird-management-url>
EOF
chmod 600 /tmp/nb-drills/netbird-config-change.yaml
if grep -RFq '<netbird-setup-key>' /tmp/nb-drills; then
  echo "FAIL: placeholder left in /tmp/nb-drills"
  exit 1
fi
$TC patch machineconfig --mode=no-reboot --patch @/tmp/nb-drills/netbird-config-change.yaml
rm -f /tmp/nb-drills/netbird-config-change.yaml
$TC read /proc/uptime | tee /tmp/nb-drills/uptime-after-change.txt
$TC get extensionserviceconfigstatuses -o json | tee /tmp/nb-drills/cfg-status-after-change.json
ADDR=$($TC get addresses) || { echo "FAIL: get addresses failed"; exit 1; }
printf '%s\n' "$ADDR" | grep -qw wt0 || { echo "FAIL: wt0 missing after config change"; exit 1; }
unset ADDR
MC=$($TC get machineconfig v1alpha1 -o jsonpath='{.spec}') || { echo "FAIL: get machineconfig failed"; exit 1; }
S=$(printf '%s\n' "$MC" | grep -c 'NB_SETUP_KEY' || true)
DBG=$(printf '%s\n' "$MC" | grep -c 'NB_LOG_LEVEL=debug' || true)
echo "counts: NB_SETUP_KEY=$S (expected 1, not 2), NB_LOG_LEVEL=debug=$DBG (expected 1)"
[ "$S" -eq 1 ] && [ "$DBG" -eq 1 ] || { echo "FAIL: unexpected machine config counts"; exit 1; }
unset MC S DBG
```

On `<netbird-peer>`, confirm the peer remains or returns online:

```bash
# Script: no — run on <netbird-peer>
netbird status --detail
```

**Pass:** uptime first field is still greater than the pre-apply uptime (same
boot); the config status `specVersion` changed from the previous value; the
machine config has exactly one `NB_SETUP_KEY` and one `NB_LOG_LEVEL=debug` (no
duplicate/concatenated entries; document replacement worked); the service
restarted, `NB_IP` is unchanged and `<netbird-peer>` reconnects without a
reboot. Record the before/after `specVersion`.

**D6 persistence and removing `NB_SETUP_KEY`:**

```bash
# Script: yes — linear persistence and key-removal checks
# Files on the host; never write config.json to disk or print its values.
FILES=$($TC list -l /var/lib/netbird) || { echo "FAIL: list /var/lib/netbird failed"; exit 1; }
printf '%s\n' "$FILES" | tee /tmp/nb-drills/var-lib-netbird.txt
unset FILES
CFG=$($TC read /var/lib/netbird/config.json) || { echo "FAIL: config.json read failed"; exit 1; }
printf '%s' "$CFG" | jq 'keys'
printf '%s' "$CFG" \
  | jq '{hasPrivateKey: ((.PrivateKey // "") != ""), hasSshKey: ((.SSHKey // "") != ""), hasPreSharedKey: ((.PreSharedKey // "") != ""), hasManagementUrl: ((.ManagementURL // "") != "")}'

# Check the setup key is absent without putting the key in argv or a file dump.
if [ -z "${NB_SETUP_KEY:-}" ] || [ "$NB_SETUP_KEY" = "<netbird-setup-key>" ]; then
  echo "FAIL: missing/placeholder NB_SETUP_KEY"
  unset CFG
  exit 1
fi
printf '%s\n' "$NB_SETUP_KEY" > /tmp/nb-drills/key.pattern
chmod 600 /tmp/nb-drills/key.pattern
if printf '%s' "$CFG" | grep -F -q -f /tmp/nb-drills/key.pattern; then
  echo "SETUP KEY PERSISTED (FAIL)"
  rm -f /tmp/nb-drills/key.pattern
  unset CFG
  exit 1
else
  echo "setup key absent from config.json (PASS)"
fi
rm -f /tmp/nb-drills/key.pattern
unset CFG

# Remove NB_SETUP_KEY by REPLACING the document: delete-selector + fresh
# non-empty environment (validation rejects empty environment; a merge patch
# would concatenate and keep the old entry).
umask 077
cat > /tmp/nb-drills/netbird-no-key.yaml <<'EOF'
apiVersion: v1alpha1
kind: ExtensionServiceConfig
name: netbird
$patch: delete
---
apiVersion: v1alpha1
kind: ExtensionServiceConfig
name: netbird
environment:
  - NB_LOG_LEVEL=info
# Self-hosted only:
#  - NB_MANAGEMENT_URL=<netbird-management-url>
EOF
chmod 600 /tmp/nb-drills/netbird-no-key.yaml
if grep -RFq '<netbird-setup-key>' /tmp/nb-drills; then
  echo "FAIL: placeholder left in /tmp/nb-drills"
  exit 1
fi
$TC patch machineconfig --mode=no-reboot --patch @/tmp/nb-drills/netbird-no-key.yaml
sleep 10
$TC read /proc/uptime
ADDR=$($TC get addresses) || { echo "FAIL: get addresses failed"; exit 1; }
printf '%s\n' "$ADDR" | grep -qw wt0 || { echo "FAIL: wt0 missing after key removal"; exit 1; }
unset ADDR
$TC service ext-netbird status
MC=$($TC get machineconfig v1alpha1 -o jsonpath='{.spec}') || { echo "FAIL: get machineconfig failed"; exit 1; }
S=$(printf '%s\n' "$MC" | grep -c 'NB_SETUP_KEY' || true)
I=$(printf '%s\n' "$MC" | grep -c 'NB_LOG_LEVEL=info' || true)
echo "counts: NB_SETUP_KEY=$S (expected 0), NB_LOG_LEVEL=info=$I (expected 1)"
[ "$S" -eq 0 ] && [ "$I" -eq 1 ] || { echo "FAIL: unexpected machine config counts after key removal"; exit 1; }
unset MC S I
```

On `<netbird-peer>`, confirm the NAS peer stays connected with the same `NB_IP`
and no new key supplied:

```bash
# Script: no — run on <netbird-peer>
netbird status --detail
```

**Pass:** `/var/lib/netbird` contains `config.json` and `state.json`, and may
contain `active_profile.json` (record exact files/modes); the `config.json`
projection shows the identity fields present and `config.json` does **not**
contain the setup key; the replacement pod/process restarted `ext-netbird`
without a node reboot, the machine config has `NB_SETUP_KEY` count **0** and
`NB_LOG_LEVEL=info` count 1, and the peer reconnects with the same `NB_IP` (or
a brief reconnect). **Fail:** merge patch leaves `NB_SETUP_KEY` in machine
config (grep count > 0), duplicate env entries, or key in `config.json`.

Reboot persistence test:

```bash
# Script: yes — linear reboot persistence test
$TC reboot
# Wait for Talos + Kubernetes, then for wt0 to return.
READY=0
for i in $(seq 1 90); do
  if $TC version >/dev/null 2>&1 \
     && ADDR=$($TC get addresses 2>/dev/null) \
     && printf '%s\n' "$ADDR" | grep -Eq '[[:space:]]wt0([[:space:]]|$)'; then
    READY=1
    break
  fi
  sleep 10
done
[ "$READY" -eq 1 ] || { echo "FAIL: scratch VM did not return with wt0 after reboot"; exit 1; }
unset READY
ADDR=$($TC get addresses) || { echo "FAIL: get addresses failed"; exit 1; }
printf '%s\n' "$ADDR" | tee /tmp/nb-drills/addresses-after-reboot.txt >/dev/null
printf '%s\n' "$ADDR" | grep -qw wt0 || { echo "FAIL: wt0 missing after reboot"; exit 1; }
unset ADDR
$TC service ext-netbird status | tee /tmp/nb-drills/service-after-reboot.txt
MC=$($TC get machineconfig v1alpha1 -o jsonpath='{.spec}') || { echo "FAIL: get machineconfig failed"; exit 1; }
S=$(printf '%s\n' "$MC" | grep -c 'NB_SETUP_KEY' || true)
echo "NB_SETUP_KEY count after reboot=$S (expected 0)"
[ "$S" -eq 0 ] || { echo "FAIL: NB_SETUP_KEY still in machine config after reboot"; exit 1; }
unset MC S
$K get nodes -o wide
```

On `<netbird-peer>`, confirm the peer reconnects with the same `NB_IP`:

```bash
# Script: no — run on <netbird-peer>
netbird status --detail
```

**Pass:** after reboot `wt0` returns with the same `NB_IP` (persisted identity),
`ext-netbird` is running, Kubernetes is Ready, the machine config still has
`NB_SETUP_KEY` count **0**, and the NAS peer is online in the NetBird
dashboard. **Fail:** new NetBird IP/identity created after reboot,
ext-netbird not running, or setup key still present in `config.json` or
machine config.

### 4. Drill 4 — peer → Traefik hostPort 443 through `wt0`, and source IP

Run the capture in terminal A on the coordinator workstation:

```bash
# Script: no — interactive Terminal A (kubectl run --rm -it tcpdump block)
# Terminal A: capture on the scratch node host (privileged hostNetwork pod)
$K -n naslos-privileged run nb-capture --rm -it --restart=Never \
  --image=nicolaka/netshoot \
  --overrides='{"spec":{"hostNetwork":true,"securityContext":{"runAsUser":0}}}' \
  -- tcpdump -ni any -c 40 'tcp port 443' \
  | tee /tmp/nb-drills/tcpdump-443-node.txt
```

If image pull or PSA blocks the capture pod, record the exact error and fall
back to the node-side Cilium/pod commands below plus logs. In terminal B:

```bash
# Script: no — interactive Terminal B (uses kubectl debug -it)
# Terminal B (scratch node): Cilium hostPort service + device selection evidence
$K -n kube-system exec ds/cilium -- cilium-dbg service list \
  | grep -E '443|HostPort' | tee /tmp/nb-drills/cilium-hostport-services.txt
$K -n kube-system logs ds/cilium --since=2h \
  | grep -i 'Devices changed' | tail -20 | tee /tmp/nb-drills/cilium-devices-changed.txt
# Optional if supported by this Cilium build:
$K -n kube-system exec ds/cilium -- cilium-dbg statedb devices 2>/dev/null \
  | grep -i wt0 || true

# And capture inside the Traefik pod netns to see the post-DNAT source IP.
TRAEFIK_POD=$($K -n naslos get pod -l app.kubernetes.io/name=traefik \
  -o jsonpath='{.items[0].metadata.name}')
TRAEFIK_CTR=$($K -n naslos get pod "$TRAEFIK_POD" -o jsonpath='{.spec.containers[0].name}')
$K -n naslos debug -it "$TRAEFIK_POD" --image=nicolaka/netshoot \
  --target="$TRAEFIK_CTR" -- tcpdump -ni any -c 20 'tcp port 443' \
  | tee /tmp/nb-drills/tcpdump-443-traefik-pod.txt
```

From `<netbird-peer>` (set `NB_IP` and `DOMAIN` there too):

```bash
# Script: no — run on <netbird-peer>
netbird status --detail | tee /tmp/nb-drills/netbird-peer-status.txt
curl -vk --resolve "$DOMAIN":443:"$NB_IP" "https://$DOMAIN/" \
  -o /dev/null -w 'HTTP %{http_code} remote=%{remote_ip}\n' \
  | tee /tmp/nb-drills/curl-dashboard-by-domain.txt
curl -vk "https://$NB_IP/" -H "Host: $DOMAIN" \
  -o /dev/null -w 'HTTP %{http_code} remote=%{remote_ip}\n' \
  | tee /tmp/nb-drills/curl-dashboard-host-header.txt
# D8 no-domain Host behavior (N3 now adds a bare-IP dashboard route):
curl -vk "https://$NB_IP/" \
  -o /dev/null -w 'HTTP %{http_code}\n' \
  | tee /tmp/nb-drills/curl-dashboard-bare-ip.txt
```

**Pass criteria:**

- `curl-dashboard-by-domain.txt` and `curl-dashboard-host-header.txt` show a
  Traefik/Authelia response (HTTP `302` to `/authelia` or `200`; **not** a
  timeout/000). A TLS warning on the scratch VM is acceptable unless the scratch
  domain certificate is valid; record the exact warning/subject.
- `curl-dashboard-bare-ip.txt` records the D8 gap found in N0 (404 then because
  routes matched `Host(<domain>)` only; N3 now renders the raw-IP route).
- `tcpdump-443-node.txt` shows `<peer-netbird-ip>` → `NB_IP:443` arriving on
  `wt0` (interface name is in the capture line).
- `tcpdump-443-traefik-pod.txt` shows the source IP Traefik sees. Expected:
  `<peer-netbird-ip>` (source preserved by Cilium hostPort DNAT). If it shows
  the node/lan IP instead, record it: that refutes the source-preservation
  expectation and means NetworkPolicy/`ipAllowList` CIDR handling behaves like
  a LAN client.
- `cilium-devices-changed.txt` includes `wt0`, and
  `cilium-hostport-services.txt` has the HostPort mapping for port 443 (the
  backend is the Traefik pod).
- Repeat the curl after `$TC service ext-netbird restart` (so `wt0` is recreated
  after Cilium is already running); it must still work. That is the N2 Connect
  path.

**Fail criteria:** timeout/reject from the NetBird peer, `wt0` never selected
in Cilium logs, hostPort mapping absent, or Traefik sees an unexpected source
IP (record which, for N3/N4). Also test the negative NetworkPolicy posture if a
LAN-only profile is used: temporarily remove the NetBird CIDR/`0.0.0.0/0` allow
on a scratch copy, confirm the peer is dropped, then restore.

### 5. Drill 5 — Talos API `:50000` and dashboard through NetBird with policy

From `<netbird-peer>`, with `NB_IP`/`DOMAIN` set:

```bash
# Script: no — run on <netbird-peer>
# Policy allows TCP 443: dashboard via domain (Host header) and overlay IP.
curl -vk --resolve "$DOMAIN":443:"$NB_IP" "https://$DOMAIN/" \
  -o /dev/null -w 'HTTP %{http_code}\n'
curl -vk "https://$NB_IP/" -H "Host: $DOMAIN" \
  -o /dev/null -w 'HTTP %{http_code}\n'

# Talos API via the overlay IP using the scratch admin talosconfig.
talosctl --talosconfig <scratch-talosconfig> \
  -e "$NB_IP" -n "$NB_IP" version \
  2>&1 | tee /tmp/nb-drills/talos-api-by-nb-ip.txt

# Talos API via the scratch domain name (map <scratch-domain> to NB_IP locally
# on the peer if DNS does not already point there).
talosctl --talosconfig <scratch-talosconfig> \
  -e "$DOMAIN" -n "$DOMAIN" version \
  2>&1 | tee /tmp/nb-drills/talos-api-by-domain.txt
```

On the scratch node, check the Talos ingress firewall posture:

```bash
# Script: yes — linear node-side ingress firewall posture check
# Capture the read in memory; never write the full machine config to disk;
# capture only matching documents.
MC=$($TC get machineconfig v1alpha1 -o jsonpath='{.spec}') || { echo "FAIL: get machineconfig failed"; exit 1; }
if printf '%s\n' "$MC" | grep -E -A4 'kind: Network(DefaultAction|Rule)Config' \
    > /tmp/nb-drills/talos-ingress-firewall.txt; then
  echo "captured Talos ingress firewall documents"
else
  echo "no Talos ingress firewall documents (default accept)"
fi
unset MC
NFT=$($TC get nftableschain -o yaml) || { echo "FAIL: get nftableschain failed"; exit 1; }
if printf '%s\n' "$NFT" | grep -E 'tcp dport.*(443|50000)|policy' \
    > /tmp/nb-drills/nftableschain.txt; then
  echo "captured nftableschain lines"
else
  echo "no matching nftableschain lines"
fi
unset NFT
```

**Pass/fail and certSAN follow-up:**

- Dashboard responses must succeed (`302`/`200`) as in drill 4.
- Talos API over `$NB_IP`: expected **PASS without any SAN patch** (Talos adds
  the `wt0` IP to the API CertSAN from `NodeAddresses`, finding 5). Record the
  exact result; an x509 failure here is a discrepancy to record.
- Talos API over `$DOMAIN`: expected to fail with x509 (`certificate is valid
  for ... not <scratch-domain>`) unless `<scratch-domain>` is already the node
  hostname/FQDN. If needed, add only `$DOMAIN` to `machine.certSANs` and
  re-test both endpoints:

```bash
# Script: no — conditional node-side certSAN follow-up (run only if the domain x509 error appears)
MC=$($TC get machineconfig v1alpha1 -o jsonpath='{.spec}') || { echo "FAIL: get machineconfig failed"; exit 1; }
if printf '%s\n' "$MC" | grep -n -A12 'certSANs:' \
    > /tmp/nb-drills/cert-sans-before.txt; then
  echo "captured explicit certSANs"
else
  echo "no explicit certSANs (expected on fresh pack install)"
fi
unset MC

# Talos strategic merge concatenates certSANs; the wt0 IP is already auto-SAN.
$TC patch machineconfig --mode=no-reboot \
  --patch "{\"machine\":{\"certSANs\":[\"$DOMAIN\"]}}"
```

Re-run both `talosctl ... version` commands. **Pass:** `-e $NB_IP` succeeds
before and after the patch; `-e $DOMAIN` shows the x509 error before the SAN
patch and succeeds afterwards (or already succeeded if covered by the node
hostname/FQDN). Record both outputs.

**Policy negative test (use the `blocked` peer or temporarily disable TCP 50000
on the second policy):**

```bash
# Script: no — run from a blocked peer/group (or with TCP 50000 temporarily disabled)
# From a peer/group not allowed by the policy:
curl -vk --max-time 10 "https://$NB_IP/" -H "Host: $DOMAIN" \
  -o /dev/null -w 'HTTP %{http_code}\n' || true
talosctl --talosconfig <scratch-talosconfig> -e "$NB_IP" -n "$NB_IP" \
  --timeout 10s version 2>&1 || true
```

**Pass:** disallowed peer/port times out or is refused; restoring the policy
restores 443/50000 access. No `All` policy exists. Record exact timeout/error.

**OS-level resilience (optional, scratch VM only):** scale Traefik to zero,
then check from `<netbird-peer>` that the dashboard fails while `talosctl -e
$NB_IP version` still succeeds (port 50000 is host-level, not Traefik). To test
without kubelet, stop kubelet on the scratch node, repeat the peer checks, then
restore it.

On the scratch node, scale Traefik to zero:

```bash
# Script: no — optional node-side OS-level resilience block
TRAEFIK_DEPLOY=$($K -n naslos get deploy -l app.kubernetes.io/name=traefik \
  -o jsonpath='{.items[0].metadata.name}')
$K -n naslos scale deploy "$TRAEFIK_DEPLOY" --replicas=0
```

From `<netbird-peer>`, confirm the dashboard fails and Talos API still works:

```bash
# Script: no — run on <netbird-peer>
curl -vk --max-time 10 --resolve "$DOMAIN":443:"$NB_IP" "https://$DOMAIN/" \
  -o /dev/null -w 'HTTP %{http_code}\n' || true    # expected failure/timeout
talosctl --talosconfig <scratch-talosconfig> -e "$NB_IP" -n "$NB_IP" version
```

On the scratch node, restore Traefik and stop kubelet for the stronger test:

```bash
# Script: no — optional node-side OS-level resilience block
$K -n naslos scale deploy "$TRAEFIK_DEPLOY" --replicas=1
$TC service kubelet stop
```

From `<netbird-peer>`, repeat (dashboard fails; Talos API over NetBird works):

```bash
# Script: no — run on <netbird-peer>
curl -vk --max-time 10 --resolve "$DOMAIN":443:"$NB_IP" "https://$DOMAIN/" \
  -o /dev/null -w 'HTTP %{http_code}\n' || true    # expected failure/timeout
talosctl --talosconfig <scratch-talosconfig> -e "$NB_IP" -n "$NB_IP" version
```

On the scratch node, restore kubelet:

```bash
# Script: no — optional node-side OS-level resilience block
$TC service kubelet start    # or reboot the scratch VM
```

**Pass:** Talos API answers over NetBird while Traefik/kubelet are stopped;
`ext-netbird` stays up because it is a machined extension service depending only
on `cri`/network, not kubelet/Traefik. Restore kubelet before continuing.

### 6. Drill 6 (remaining) — disconnect, re-enrolment negative, cleanup

**Local disconnect test (delete the whole `ExtensionServiceConfig`):**

```bash
# Script: yes — linear node-side disconnect check
cat > /tmp/nb-drills/netbird-delete.yaml <<'EOF'
apiVersion: v1alpha1
kind: ExtensionServiceConfig
name: netbird
$patch: delete
EOF
$TC patch machineconfig --mode=no-reboot --patch @/tmp/nb-drills/netbird-delete.yaml
sleep 10
$TC read /proc/uptime
SVC=$($TC get svc -o json) || { echo "FAIL: get svc failed"; exit 1; }
N=$(printf '%s' "$SVC" | jq -s '[.[] | select(.metadata.id == "ext-netbird")] | length') || { echo "FAIL: jq parse failed"; unset SVC; exit 1; }
echo "ext-netbird resource count=$N (expected 0)"
[ "$N" -eq 0 ] || { echo "FAIL: ext-netbird still present"; unset SVC N; exit 1; }
unset SVC N
ADDR=$($TC get addresses) || { echo "FAIL: get addresses failed"; exit 1; }
if printf '%s\n' "$ADDR" | grep -qw wt0; then
  echo "FAIL: wt0 still present"
  exit 1
else
  echo "wt0 gone (PASS)"
fi
unset ADDR
$TC service ext-netbird status 2>&1 || true
```

On `<netbird-peer>`, confirm the NAS peer goes offline while the management
server keeps the peer entry (not deleted):

```bash
# Script: no — run on <netbird-peer>
netbird status --detail
```

**Pass:** node uptime unchanged (no reboot), `ext-netbird` stops/service absent
(`jq` length 0), `wt0` disappears, peer shows offline in the dashboard while
remaining listed (D8 does not require a NetBird API token; none is stored).

**Restore for the next test (if you want the VM connected again):** re-apply the
key-free replacement, which reconnects with the persisted identity:

```bash
# Script: no — conditional node-side restore block (run only if you want the VM connected again)
$TC patch machineconfig --mode=no-reboot --patch @/tmp/nb-drills/netbird-no-key.yaml
sleep 10
ADDR=$($TC get addresses) || { echo "FAIL: get addresses failed"; exit 1; }
printf '%s\n' "$ADDR" | grep -qw wt0 || { echo "FAIL: wt0 missing after restore"; exit 1; }
unset ADDR
MC=$($TC get machineconfig v1alpha1 -o jsonpath='{.spec}') || { echo "FAIL: get machineconfig failed"; exit 1; }
S=$(printf '%s\n' "$MC" | grep -c 'NB_SETUP_KEY' || true)
echo "NB_SETUP_KEY count after restore=$S (expected 0)"
[ "$S" -eq 0 ] || { echo "FAIL: NB_SETUP_KEY present after restore"; exit 1; }
unset MC S
```

**Negative re-enrolment test (optional, after all other checks; destructive to
the NAS peer identity):** in the NetBird dashboard delete the NAS peer while
`NB_SETUP_KEY` is absent, then restart `ext-netbird` on the scratch node:

```bash
# Script: no — optional negative re-enrolment block (node side)
$TC service ext-netbird restart
sleep 20
$TC read /var/log/netbird/client.log | tail -100 \
  | sed -E 's/(NB_SETUP_KEY=|setup-key[=: ]+)[^ ]+/\1<redacted>/g' \
  > /tmp/nb-drills/relogin-without-key.log
tail -100 /tmp/nb-drills/relogin-without-key.log
```

On `<netbird-peer>`, confirm no new peer appears:

```bash
# Script: no — run on <netbird-peer>
netbird status --detail
```

**Expected:** headless client cannot re-register with an empty setup key
(login/SSO required; logs show the failure/interactive flow), and no new peer
appears. Then create a fresh one-off key, enter it with `read -rs` and apply a
replacement patch (delete-selector + fresh document; the key-bearing file is
0600 and removed immediately):

```bash
# Script: no — manual fresh-key re-enrolment block (needs read -rs and a newly created key)
umask 077
read -rs NB_SETUP_KEY
if [ -z "${NB_SETUP_KEY:-}" ] || [ "$NB_SETUP_KEY" = "<netbird-setup-key>" ]; then
  echo "FAIL: enter the fresh one-off setup key"; exit 1
fi
cat > /tmp/nb-drills/netbird-fresh-key.yaml <<EOF
apiVersion: v1alpha1
kind: ExtensionServiceConfig
name: netbird
\$patch: delete
---
apiVersion: v1alpha1
kind: ExtensionServiceConfig
name: netbird
environment:
  - NB_SETUP_KEY=$NB_SETUP_KEY
# Self-hosted only:
#  - NB_MANAGEMENT_URL=<netbird-management-url>
EOF
chmod 600 /tmp/nb-drills/netbird-fresh-key.yaml
if grep -RFq '<netbird-setup-key>' /tmp/nb-drills; then
  echo "FAIL: placeholder left in /tmp/nb-drills"; exit 1
fi
$TC patch machineconfig --mode=no-reboot --patch @/tmp/nb-drills/netbird-fresh-key.yaml
rm -f /tmp/nb-drills/netbird-fresh-key.yaml
```

Confirm re-enrolment succeeds (new peer/IP possibly) and record the exact
redacted log lines to prove N2's "ask for a fresh key when re-enrolment is
needed" behaviour. Then remove the key again (re-apply
`/tmp/nb-drills/netbird-no-key.yaml`) before leaving the VM.

**Cleanup / record:** `unset NB_SETUP_KEY`; remove key material and the drill
script with
`rm -f /tmp/nb-drills/key.pattern /tmp/nb-drills/netbird-config*.yaml /tmp/nb-drills/netbird-fresh-key.yaml /tmp/nb-drill.sh`;
verify `grep -RF '<netbird-setup-key>' /tmp/nb-drills` finds nothing and no
key-bearing file remains. Leave the scratch VM usable; either delete the
`ExtensionServiceConfig` or leave the key-free document configured for N1/N2
repeat drills (record which). Never carry a real setup key into the PR;
summarize each drill in `docs/netbird.md` findings 4–7 with command outputs
(redacted) and PROVEN/REFUTED verdicts.


## Scratch VM live drill results (2026-12-27)

Run on the local scratch VM only (Talos `v1.14.7` with the 0.7.89 ZFS-only
schematic at the start), using a real one-off setup key that was entered only
into a `0600` patch file, removed from the machine config after enrolment, and
never written to the repo. Outputs were kept in `/tmp/nb-drills` without the
key and the key-bearing files were deleted after the drill.

- **N1 path (upgrade to the shipped image):** `talosctl upgrade --image
  factory.talos.dev/installer/e9b08940…0c21:v1.14.8` succeeded from `v1.14.7`
  (N1's web-upgrader path requires the patch bump per finding 3; the manual
  same-version `talosctl upgrade` path was not tried). After the
  reboot the node was `Ready` on Kubernetes `v1.37.0`, Talos `v1.14.8`, with
  `ExtensionStatus` `zfs 2.4.4-v1.14.8`, `netbird 0.82.0` and schematic
  `e9b08940bd0f10cfa3737d241ae24887f63a018a0ec11a13319c0a806b510c21`.
  `ext-netbird` was absent until configured (inert until configured confirmed).
- **Drill 2 (apply, no reboot):** `talosctl patch machineconfig
  --mode=no-reboot` with an `ExtensionServiceConfig` carrying `NB_SETUP_KEY`
  enrolled the node; `/proc/uptime` rose from 1289 s to 1296 s (same boot),
  `ext-netbird` reached `Running`, and `wt0` appeared at `100.89.77.123/16`
  (plus an IPv6 address). `ExtensionServiceConfigStatuses` had `netbird` with
  `phase: running`, `specVersion: "1"`.
- **Drill 6 (key removal and persistence):** replacing the document (delete
  selector for `name: netbird` plus a fresh `NB_LOG_LEVEL=info` environment)
  removed the key (`NB_SETUP_KEY` occurrences in the machine config: 0), the
  service restarted without a reboot, and the node stayed connected. After
  `talosctl reboot` the node returned in about 95 s, the same `wt0` address
  returned, the service was `Running`, and no key was present. **Not
  verified:** the negative re-enrolment-without-key test, the dashboard
  peer-deletion check, and the fresh-key re-enrolment block (they need
  dashboard access to the account).
- **Drill 7 (status shapes):** captured `svc ext-netbird` (`spec.running:
  true`, `healthy: false`, `unknown: true`), `AddressStatus` `wt0/100.89.77.123/16`
  and the config status (`phase: running`, `specVersion: "1"`); these are the
  shapes N2 parses. Note that `healthy: false` was observed while the service
  was `Running`; N2 must not treat `healthy: false` as disconnected.
- **Drill 4 (hostPort 443 on the overlay IP, node-local):** Cilium logs show `Devices
  changed [enp1s0 wt0]`, `wt0` is `Selected` in `statedb devices`, and a
  Cilium `HostPort 0.0.0.0:443/TCP` service points at the Traefik pod. From a
  host-network pod on the node, `https://100.89.77.123/` with
  `Host: naslos-scratch.local` and SNI answered `302` (the Authelia redirect);
  the bare-IP request answered `404` (the D8 gap until N3). After
  `talosctl service ext-netbird restart`, `wt0` returned in 4 s and the `302`
  still held. **Not verified:** traffic from a separate NetBird peer and the
  source IP Traefik sees, i.e. true peer-over-overlay reachability (no second
  peer could be enrolled on the workstation without root; it was not enrolled
  with the node's key).
- **Talos dashboard warning while unconfigured:** with the extension installed
  but no `ExtensionServiceConfig`, Talos boot's `startAllServices` task waits
  for `ext-netbird` and the dashboard logs `task startAllServices (1/1):
  service "ext-netbird" to be up/finished` every 15 s (the node is otherwise
  up and healthy). With a config present the task completes in about 6 s.
  Recorded as cosmetic; N2's Connect removes it.
- **Overlay address in Talos/etcd:** once `wt0` exists Talos includes it in its
  node addresses and the single-node etcd advertises its peer URL on the
  overlay (`https://100.89.77.123:2380`; client URL stays the LAN IP). Removing
  the `ExtensionServiceConfig` brought `wt0` down in about 4 s; etcd
  re-selected the LAN peer URL and the cluster stayed `Ready`. Re-adding a
  key-free config document reconnected from the persisted `/var` state in about
  4 s with the same overlay IP. N3 later pinned the etcd/kubelet address
  subnets to the LAN subnet (FR-NB-12), so the control plane is independent of
  NetBird.
- **Drill 5 (Talos API listener on the overlay IP, node-local):**
  `openssl s_client` to `100.89.77.123:50000` presented the Talos API
  certificate (`CN=talos-la0-44b`, TLS 1.3) and then `alert certificate
  required` (mTLS), so the API listener answers on the overlay IP from the
  node itself. **Not verified:** a peer reaching it under the recommended
  NetBird policy, the certificate SAN behaviour over `wt0`, and API resilience
  with Traefik/kube-apiserver stopped (same second-peer limitation).
