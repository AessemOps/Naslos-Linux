# NetBird remote access on Talos (N0 spike findings)

**Date:** 2026-12-18
**Branch:** `spike/netbird-talos` (docs only)
**Scope:** N0 of the 1.0 roadmap. The production node was not contacted. Every
result below is based on the Image Factory API and pinned upstream sources;
findings that require a live node are marked **UNVERIFIED-needs-scratch-VM**
with an exact drill in [Scratch VM drill plan](#scratch-vm-drill-plan). The
coordinator now has a scratch VM (current schematic, installer profile) and will
execute that plan there.

Upstream pins used for evidence:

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
| 4 | Does a NetBird peer reach Traefik hostPort 443 through `wt0`, and what source IP do Traefik/NetworkPolicies see? | **UNVERIFIED-needs-scratch-VM** (source analysis predicts yes; source IP should be `<peer-netbird-ip>`) |
| 5 | Do Talos API :50000 and the dashboard work through NetBird with a NetBird policy? | **UNVERIFIED-needs-scratch-VM** (policy can express both; Talos API certSAN gap and dashboard Host routing need attention) |
| 6 | Where is enrolment state persisted, and can `NB_SETUP_KEY` be removed after enrolment? | **PROVEN** (source/manifest); live reboot/re-enrolment confirmation in the scratch drill |
| 7 | How does the API read `ext-netbird` state and the `wt0` address? | **PROVEN** (resource schema and existing API helpers); live output in the scratch drill |

## Spike findings

### 1. Extension availability and schematic ID — PROVEN

**Talos pin and schematic today.** The pack pins Talos `v1.14.7`
(`scripts/build-install-pack.sh:55`, `bootstrap/vm/naslos-vm.yaml:47`,
`bootstrap/installer/naslos-installer.yaml.tmpl:52`), and the schematic with
ZFS only (`bootstrap/schematic/naslos.yaml:10-15`) hashes to
`4dd8e3a8b6203d3c14f049da8db4d3bb0d6d3e70c5e89dfcc1e709e81914f63c`
(`scripts/build-install-pack.sh:56`, `charts/naslos/values-vm.yaml:277`,
`docs/installer-contract.md:256-260`).

**Extension is listed for v1.14.7.** The Image Factory official extension list
at <https://factory.talos.dev/version/v1.14.7/extensions/official> reports:

- `siderolabs/netbird` → `ghcr.io/siderolabs/netbird:0.82.0`
- `siderolabs/zfs` → `ghcr.io/siderolabs/zfs:2.4.4-v1.14.7`

The same list at `v1.14.8` reports the same NetBird `0.82.0` (and ZFS
`2.4.4-v1.14.8`). So the extension is available at the pin and survives the
next 1.14 patch bump unchanged.

The extension is documented to be configured through an
`ExtensionServiceConfig` ([Extension Services](https://docs.siderolabs.com/talos/v1.14/build-and-extend-talos/custom-images-and-development/extension-services);
`siderolabs/extensions` `v1.14.7` `network/netbird/README.md:11-40`, which uses
`NB_SETUP_KEY` for Cloud and adds `NB_MANAGEMENT_URL` + `NB_ADMIN_URL` for
self-hosted management) and its service manifest is named `netbird`,
entrypoint `netbird up --foreground-mode`, with `NB_SETUP_KEY` supplied as
container environment (`network/netbird/netbird.yaml:1-63`).

**New schematic accepted by the Image Factory.** Posting the current schematic
reproduces the pinned ID; posting the same schematic plus
`siderolabs/netbird` returns a new ID:

```console
$ curl -sS -X POST --data-binary @bootstrap/schematic/naslos.yaml \
    https://factory.talos.dev/schematics
{"id":"4dd8e3a8b6203d3c14f049da8db4d3bb0d6d3e70c5e89dfcc1e709e81914f63c",
 ...}

$ cat >> /tmp/netbird-schematic.yaml <<'EOF'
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
--mode <mode>` (`rust/api/src/talos.rs:572-592`); the network settings flow
uses `--mode=no-reboot`/`try` with a watchdog (`rust/api/src/network/changes.rs:1-28`),
and the admin talosconfig is mounted at `/var/run/secrets/talos.dev/config`
via `TALOSCONFIG` (`charts/naslos/templates/api-deployment.yaml:259-267,675-679,782-788`;
resolved in `rust/api/src/talos.rs:789-808`).

**UX consequence:** "Connect" can take effect immediately (a few seconds of
`ext-netbird` restart), not after a reboot. "Disconnect" by deleting the
document stops the OS service immediately; the management server may keep
listing the peer as offline until its retention timeout, so N2 should document
that and the UI must not promise server-side deletion (D8 forbids a NetBird API
token).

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
factory.talos.dev/installer/<new-schematic>:<same-version>` (and must handle
the A/B rollback detection carefully, because a retry would see the same
version).

**Release consequence (matches the roadmap instruction):** unless N1 also
changes the web upgrader, the schematic release **must pair with a Talos patch
bump** (for example `v1.14.7` → `v1.14.8`; both resolve NetBird `0.82.0`).
That makes `target_talos > running`, so `check_order` accepts the Talos
operation and `ops.rs::talos` runs the installer image with the new schematic.
The existing release guard and `scripts/check-system-pins.sh` already force
`TALOS_VERSION` and `talosctl` to match, so a patch bump is lockstep with the
installer release.

### 4. NetBird peer → Traefik hostPort 443 through `wt0` and the source IP — UNVERIFIED-needs-scratch-VM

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
drop it until N3 adds the NetBird CIDR. For per-app Local/Private exposure,
Traefik `ipAllowList.sourceRange` currently receives only the single
`apps.localOnlyCIDR` (fallback `nfsClientCIDR`), not an array
(`rust/api/src/routing.rs:123-127,361-367`;
`charts/naslos/templates/api-deployment.yaml:500-501`;
`charts/naslos/values.yaml:699-701`); a NetBird peer's source IP will not match
the LAN CIDR until N4 extends that to a list.

**What must be measured live (drill 4):**

1. From a NetBird peer, request the dashboard/app via the node's NetBird IP
   (Host header or `--resolve`). Confirm it reaches Traefik (not timeout).
2. Confirm Cilium selected `wt0` and attached the datapath (logs show
   `Devices changed` including `wt0`; `cilium-dbg` state shows it selected).
3. Capture on `wt0` and at the pod/Traefik side; confirm the source seen by
   Traefik/NetworkPolicy is `<peer-netbird-ip>` and that `ipAllowList` and
   `NetworkPolicy` behave accordingly. If Cilium turns out to SNAT hostPort
   traffic to the node IP, the source seen would instead be the node/LAN
   address; the drill decides before N3/N4 write CIDR allowlists.
4. Confirm hostPort 443 remains reachable when `wt0` appears **after** Cilium
   was already running (the N2 connect case), not only when NetBird starts at
   boot.

Until this is run on a scratch VM, the result is
**UNVERIFIED-needs-scratch-VM**.

### 5. Talos API :50000 and dashboard through NetBird with a policy — UNVERIFIED-needs-scratch-VM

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

**Two gaps found in this repo that the drill and N3 must cover:**

1. **Talos API server certificate SANs.** Talos API mTLS verifies the node's
   server certificate for the endpoint used. The repository currently adds
   `machine.certSANs` only through the network-change handler
   (`rust/api/src/network/patch.rs:415-438`), and has no static certSAN for
   `<nas-domain>` or a NetBird IP. The NetBird IP (`wt0`) is created after the
   Talos certificate is generated, so it will not be in the certificate unless
   N2/N3 adds `<nas-domain>` (and optionally `<node-netbird-ip>`) to
   `machine.certSANs` via the same guarded patch path. Otherwise `talosctl`
   using the admin talosconfig will fail certificate verification when pointed
   at `<nas-domain>` or `<node-netbird-ip>` (record the exact error in the
   drill). The ACME wildcard certificate only covers Traefik; it does not cover
   the Talos API certificate.
2. **Dashboard-by-IP fallback (D8, no managed domain).** All dashboard/API/portal
   IngressRoutes match `Host(<domain>)` only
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

### 6. Enrolment state under `/var` and removing `NB_SETUP_KEY` — PROVEN (source/manifest), live confirmation in drill

**Persistence locations.** The `siderolabs/netbird` `v1.14.7` manifest
(`network/netbird/netbird.yaml:15-50`) sets:

- `NB_CONFIG=/var/lib/netbird/config.json` (bind-mount `/var/lib/netbird`)
- `NB_DAEMON_ADDR=unix:///var/run/netbird/netbird.sock` (bind-mount
  `/var/run/netbird`, `HOME=/var/run/netbird`)
- `NB_LOG_FILE=console,/var/log/netbird/client.log` (bind-mount
  `/var/log/netbird`)
- `NB_DISABLE_PROFILES=true`

NetBird's `profilemanager` defaults the config/state directory to
`/var/lib/netbird/` (`client/internal/profilemanager/service.go:67-86`); with
`NB_DISABLE_PROFILES=true` its persistent DNS/route/firewall state is
`/var/lib/netbird/state.json` (`service.go:456-474`;
`client/internal/statemanager/store.go:28-66`). The config JSON holds the
peer's WireGuard private key and management URL
(`client/internal/profilemanager/config.go:108-121,445-507`). Setup keys are
not stored in the config file ([NetBird bootstrap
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
Removing just the `NB_SETUP_KEY` entry from the `ExtensionServiceConfig`
environment (keeping the document named `netbird` and, for self-hosted,
`NB_MANAGEMENT_URL` + `NB_ADMIN_URL`) restarts `ext-netbird`; the service reads the persisted
`/var/lib/netbird/config.json` and reconnects with the same NetBird identity
and IP.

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
connect, remove `NB_SETUP_KEY` only, confirm restart without node reboot, reboot
and confirm reconnection with the same NetBird IP; then test deleting the peer
in the dashboard and confirm headless re-enrol fails without a key.

### 7. API status read path: `ext-netbird` and `wt0` address — PROVEN (source), live output in drill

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
`addresses_by_link(&talos.addresses().await?)?` and take `"wt0"`. That gives the
bare NetBird IP; if the prefix length is wanted, parse `spec.address` directly
from the same JSON.

**Status semantics without a NetBird API token (D8).** `connected` cannot be
queried from NetBird Management unless the operator supplies a token (not in
scope). The API can report `running` from `svc/ext-netbird`, `netbirdIp` from
`wt0`, and derive "connected" as service running plus a valid global `wt0`
address, plus its own last-success timestamp; `last-seen` can be updated by the
status poll/apply. For richer state, read `ext-netbird` logs
(`talosctl read /var/log/netbird/client.log`) only for diagnostics, never for
credentials.

**Scratch-VM drill 7** records the actual JSON shapes/IDs so N2 can pin tests
to them.

## Implications for N1–N5

### N1 — schematic and installer lockstep

- Add `siderolabs/netbird` to `bootstrap/schematic/naslos.yaml`; new ID
  **`e9b08940bd0f10cfa3737d241ae24887f63a018a0ec11a13319c0a806b510c21`**.
- Update every pin in the same change: `scripts/build-install-pack.sh:53-61`,
  `bootstrap/vm/naslos-vm.yaml:41-47,59`,
  `bootstrap/installer/naslos-installer.yaml.tmpl:52`,
  `charts/naslos/values-vm.yaml:275-277`, `docs/installer-contract.md:256-260,287-288`,
  `docs/bootstrap.md:45-50`, `docs/deployment.md:492`, `docs/gpu.md:158`, the
  historical ID in this document, and any other schematic references. The pack metadata is generated from
  `scripts/build-install-pack.sh`; `scripts/check-release-version.sh`/
  `scripts/audit.sh` guard the rest.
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
  `Nasos-Installer` must ship the same `X.Y.Z` per AGENTS.md.

### N2 — enrolment API, key custody, status

- Apply `ExtensionServiceConfig` through the existing
  `TalosClient::patch_config` path using the guarded `--mode=try`/`no-reboot`
  and watchdog pattern of FR-NET (`network/changes.rs`). Config apply restarts
  `ext-netbird` without a reboot; deleting the document stops it.
- Store the setup key in the `naslos-keys` Secret, never return/log it, and
  scope it: one-off/limited-use setup key with auto-assigned group `naslos`.
  After the peer connects, patch the `ExtensionServiceConfig` to drop only the
  `NB_SETUP_KEY` env entry (keep the document, and keep `NB_MANAGEMENT_URL` and
  `NB_ADMIN_URL` for self-hosted). Purge/rotate the Secret when no longer needed. If the peer is
  later removed/expired on the management server, the UI must ask for a fresh
  key (finding 6).
- Default management URL is NetBird Cloud (`https://api.netbird.io:443`,
  `client/internal/profilemanager/config.go:35-36`); for a custom URL, set
  `NB_MANAGEMENT_URL` and `NB_ADMIN_URL` (extension README `:26-35`) with the
  D7 validation (https only, SSRF guard). No management/signal/relay server is
  hosted by Naslos.
- Add `<nas-domain>` (and optionally the NetBird IP, or use the DNS name) to
  Talos `machine.certSANs` through the existing guarded certSAN patch path so
  the Talos API mTLS verifies over NetBird; do the certSAN patch after/during
  enrolment and include it in the revert snapshot.
- Read status with a new `TalosClient::services()` helper
  (`talosctl get svc -o json`) for `metadata.id == "ext-netbird"`, plus the
  existing `addresses()`/`addresses_by_link()` for `wt0` (finding 7). Report
  service state + IP + last apply/poll; do not claim management-plane peer
  deletion (no NetBird API token).

### N3 — admin dashboard over NetBird

- CIDRs to allow: the account's actual NetBird IPv4 `/16` is a random block in
  `100.64.0.0/10`; allowing the whole `100.64.0.0/10` is safe (CGNAT, not
  public) and covers account network-range changes. If the account has a
  custom network range or IPv6 range, include those CIDRs too. Keep LAN CIDR
  for local clients.
- The chart's `networkPolicy.ingressPluginsCIDR`, `publicIngressCIDR`,
  `nfsClientCIDR`, and `apps.localOnlyCIDR` are single strings
  (`charts/naslos/values.yaml:1088-1124,699-701`) and the templates emit one
  `ipBlock`/one `sourceRange`; N3/N4 must extend these to accept multiple CIDRs
  (or add a dedicated NetBird CIDR field rendered alongside them). The
  installer/VM overlays already have `publicIngressCIDR: 0.0.0.0/0`, which
  admits peers at Traefik's NetworkPolicy, but a LAN-only profile does not, and
  per-app Local/Private `ipAllowList` still needs the NetBird CIDR.
- Publish `nas.<domain>` as an A record to `<node-netbird-ip>` via the existing
  managed DNS providers (D8), reconciling when `wt0` changes (re-enrolment or
  account range change). Never publish a public record for a Private app.
- Without a managed domain, add a dashboard route for the raw NetBird IP (or
  document that `<domain>` must be the IP), accepting the certificate/cookie
  warning; current routes are `Host(<domain>)` only.
- Keep the Talos API certSAN patch and the firewall notes from finding 5 in the
  N3/N6 checklist.

### N4 — Private app exposure

- Add `exposure.level: local|private|public` and migrate existing flags.
  Private publishes `<app>.<domain>` A → NetBird IP and gives `<app>.<domain>`
  a Traefik route whose `ipAllowList.sourceRange` is `[LAN, NetBird]`; never
  publish a public CNAME/record.
- Change `routing::Spec.local_only_cidr: String` and
  `EXPOSURE_LOCAL_ONLY_CIDR` to a CIDR list (Traefik's `sourceRange` already
  accepts an array; `rust/api/src/routing.rs:361-367` currently emits one
  entry). Local-only continues to use the LAN name; Private adds the NetBird
  DNS name/record.
- Reconcile DNS records idempotently when levels change or the NetBird IP
  changes, following FR-DNS-09 record ownership/adoption rules.
- Source-IP caveat from finding 4: the actual peer source IP must be confirmed
  on the scratch VM before finalizing the allowlist; if Cilium SNATs hostPort
  traffic to the node IP, the allowlist policy behaves like a LAN client
  instead.

### N5 — UI flow

- "Connect" is immediate (service restart, no reboot): after applying the
  config, show pending while `ext-netbird` starts and poll `wt0`; never tell
  the user a reboot is required.
- Instruct: create a NetBird account (link), create a **one-off/limited-use**
  setup key with auto-assigned group `naslos`, paste into Connect, then show
  status (service state, NetBird IP, `https://<nas-domain>` dashboard URL).
- Remove the key after successful enrolment; explain that a key is requested
  again only if the peer/login is invalidated, and that "Disconnect" stops the
  local client (server-side peer removal is outside Naslos without a NetBird
  API token).
- Add "Add a phone or laptop" steps with official client links and the
  dashboard/rescue caveat for nodes without a managed domain (D8). Reuse the
  same flow as wizard step 7. Add the Local/Private/Public exposure selector
  to app install/configure forms.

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
`<netbird-management-url>` / `<netbird-admin-url>` (self-hosted only; omit for
NetBird Cloud), `<netbird-peer>` (a second device with the NetBird client),
`<peer-netbird-ip>`. Never paste a real setup key or a private key into the PR;
record only pass/fail and redacted output.

All commands use explicit scratch paths and variables. Do not rely on a default
kubeconfig/talosconfig (it may point elsewhere). Run the commands from a bash
shell; the `jq` queries assume the repo workstation tooling (Python3 or
`talosctl get ...` table output are fine fallbacks if `jq` is missing).

### 0. Variables, preflight and domain

```bash
export TALOSCONFIG=<scratch-talosconfig>
export KUBECONFIG=<scratch-kubeconfig>
export SCRATCH_IP=<scratch-ip>
export TC="talosctl --talosconfig $TALOSCONFIG -n $SCRATCH_IP"
export K="kubectl --kubeconfig $KUBECONFIG"
export NEW_SCHEMATIC=e9b08940bd0f10cfa3737d241ae24887f63a018a0ec11a13319c0a806b510c21
mkdir -p /tmp/nb-drills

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
$TC upgrade \
  --image factory.talos.dev/installer/${NEW_SCHEMATIC}:v1.14.7 \
  --drain=false --wait=true --timeout 20m \
  | tee /tmp/nb-drills/upgrade-same-version.txt

# Wait for the node and Kubernetes to return.
for i in $(seq 1 60); do
  if $TC version >/dev/null 2>&1 && $K get nodes --no-headers 2>/dev/null | grep -q ' Ready '; then
    break
  fi
  sleep 10
done

$TC version | tee /tmp/nb-drills/version-after.txt
$K get nodes -o wide
$TC get extensions | tee /tmp/nb-drills/extensions-after.txt
$TC get addresses | tee /tmp/nb-drills/addresses-after-upgrade.txt
```

**Expected / pass:**

- `talosctl upgrade` succeeds against the same Talos `v1.14.7` (our finding 3
  says Talos preflight allows this; the web API, not `talosctl`, is the
  restriction). The VM reboots once and returns Ready.
- `extensions-after.txt` contains `netbird` at `0.82.0` (exact Name/Version
  formatting is recorded), ZFS remains, and no `wt0` address exists yet.

**Deviation branch:** if `talosctl upgrade` rejects the same version (record the
exact error in `/tmp/nb-drills/upgrade-same-version.txt`), run the patch-bump
variant and continue on `v1.14.8`:

```bash
$TC upgrade \
  --image factory.talos.dev/installer/${NEW_SCHEMATIC}:v1.14.8 \
  --drain=false --wait=true --timeout 20m
```

Also check the service was created but is waiting for config (expected from
`depends: configuration: true`):

```bash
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
4. Create a one-off/limited-use setup key with auto-assigned group `naslos`;
   copy it as `<netbird-setup-key>`. For self-hosted management also note
   `<netbird-management-url>` and `<netbird-admin-url>`.
5. Install the NetBird client on the second device `<netbird-peer>`, log into
   the same account, put it in `test-clients` (or create the key/assignment for
   it), and verify it is connected. Record `<peer-netbird-ip>` from
   `netbird status --detail`.

**Pass:** the account has only the two scoped `test-clients → naslos` policies,
the setup key is auto-grouped `naslos`, and `<netbird-peer>` is online with a
`100.64.0.0/10` (or configured network range) overlay IP.

### 3. Drills 2, 6 (initial part) and 7 — apply config, live restart, status, persistence, key removal

Create the `ExtensionServiceConfig` patch (self-hosted lines commented out for
Cloud):

```bash
cat > /tmp/nb-drills/netbird-config.yaml <<'EOF'
apiVersion: v1alpha1
kind: ExtensionServiceConfig
name: netbird
environment:
  - NB_SETUP_KEY=<netbird-setup-key>
# Self-hosted only:
#  - NB_MANAGEMENT_URL=<netbird-management-url>
#  - NB_ADMIN_URL=<netbird-admin-url>
EOF

# Confirm we are on the scratch VM and record uptime (no-reboot criterion).
$TC read /proc/uptime | tee /tmp/nb-drills/uptime-before-apply.txt

# Apply the config without reboot.
$TC patch machineconfig --mode=no-reboot --patch @/tmp/nb-drills/netbird-config.yaml \
  | tee /tmp/nb-drills/apply-config.txt

# Wait for wt0 to appear.
for i in $(seq 1 45); do
  $TC get addresses | grep -Eq '[[:space:]]wt0([[:space:]]|$)' && break
  sleep 2
done
```

**D2 status/table output:**

```bash
$TC get addresses | tee /tmp/nb-drills/addresses.txt
WT0_PREFIX=$($TC get addresses -o json | jq -sr '.[] | select(.spec.linkName == "wt0") | .spec.address' | grep -m1 '\.')
export WT0_PREFIX
export NB_IP=${WT0_PREFIX%/*}
echo "WT0_PREFIX=$WT0_PREFIX NB_IP=$NB_IP"

$TC read /proc/uptime | tee /tmp/nb-drills/uptime-after-apply.txt
$TC service ext-netbird status | tee /tmp/nb-drills/service-status.txt
$TC get svc ext-netbird -o json | tee /tmp/nb-drills/svc-ext-netbird.json
$TC get extensionserviceconfigs | tee /tmp/nb-drills/cfg-table.txt
$TC get extensionserviceconfigstatuses -o json | tee /tmp/nb-drills/cfg-status.json
$TC get extensions -o json | tee /tmp/nb-drills/extensions.json
```

**D2 pass:** `uptime-after-apply` has a larger first number than
`uptime-before-apply` (same boot; no reboot); `ext-netbird` is running/healthy
(or healthy-unknown, record), `get svc` has `metadata.id == "ext-netbird"` with
`spec.running == true`; `wt0` has an IPv4 prefix inside `<account-nb-cidr>`
(`NB_IP` = `<node-netbird-ip>`); `extensionserviceconfigstatuses` has `netbird`
with a non-empty `specVersion`; the NetBird dashboard shows the new NAS peer
connected, in group `naslos`, with IP `NB_IP`. **D7 pass:** capture the exact
resource JSON shapes/IDs in `/tmp/nb-drills/svc-ext-netbird.json`,
`cfg-status.json`, `addresses.txt`, and `extensions.json` for N2 parser tests.

**D2 second apply — config change restarts service, no reboot:**

```bash
cat > /tmp/nb-drills/netbird-config-change.yaml <<'EOF'
apiVersion: v1alpha1
kind: ExtensionServiceConfig
name: netbird
environment:
  - NB_SETUP_KEY=<netbird-setup-key>
  - NB_DISABLE_PROFILES=true
# Self-hosted only:
#  - NB_MANAGEMENT_URL=<netbird-management-url>
#  - NB_ADMIN_URL=<netbird-admin-url>
EOF
$TC patch machineconfig --mode=no-reboot --patch @/tmp/nb-drills/netbird-config-change.yaml
$TC read /proc/uptime | tee /tmp/nb-drills/uptime-after-change.txt
$TC get extensionserviceconfigstatuses -o json | tee /tmp/nb-drills/cfg-status-after-change.json
$TC get addresses | grep -w wt0
netbird status --detail   # run on <netbird-peer>; peer should remain/return online
```

**Pass:** uptime first field is still greater than the pre-apply uptime (same
boot), the config status `specVersion` changed from the previous value, the
service restarted, `NB_IP` is unchanged and `<netbird-peer>` reconnects without
a reboot. Record the before/after `specVersion`.

**D6 persistence and removing `NB_SETUP_KEY`:**

```bash
# Files on the host; do not print the private key.
$TC list -l /var/lib/netbird | tee /tmp/nb-drills/var-lib-netbird.txt
$TC read /var/lib/netbird/config.json > /tmp/nb-drills/nb-config.redacted.json
jq 'keys' /tmp/nb-drills/nb-config.redacted.json
jq 'del(.PrivateKey, .privateKey, .private_key)' /tmp/nb-drills/nb-config.redacted.json
grep -Fq '<netbird-setup-key>' /tmp/nb-drills/nb-config.redacted.json \
  && echo "SETUP KEY PERSISTED (FAIL)" || echo "setup key absent from config.json (PASS)"
rm -f /tmp/nb-drills/nb-config.redacted.json

# Remove ONLY NB_SETUP_KEY (keep the ExtensionServiceConfig document).
cat > /tmp/nb-drills/netbird-no-key.yaml <<'EOF'
apiVersion: v1alpha1
kind: ExtensionServiceConfig
name: netbird
environment:
  - NB_DISABLE_PROFILES=true
# Self-hosted only (keep both):
#  - NB_MANAGEMENT_URL=<netbird-management-url>
#  - NB_ADMIN_URL=<netbird-admin-url>
EOF
$TC patch machineconfig --mode=no-reboot --patch @/tmp/nb-drills/netbird-no-key.yaml
sleep 10
$TC read /proc/uptime
$TC get addresses | grep -w wt0
$TC service ext-netbird status
netbird status --detail   # run on <netbird-peer>: NAS peer should stay connected,
                          # same NB_IP, no new key supplied
```

**Pass:** `/var/lib/netbird` contains `config.json` and `state.json` (record
exact files/modes); `config.json` holds the identity fields and **not** the
setup key; removing the key restarts `ext-netbird` without a node reboot and
the peer reconnects with the same `NB_IP` (or a brief reconnect).

Reboot persistence test:

```bash
$TC reboot
# Wait for Talos + Kubernetes, then for wt0 to return.
for i in $(seq 1 90); do
  if $TC version >/dev/null 2>&1 && $TC get addresses 2>/dev/null | grep -Eq '[[:space:]]wt0([[:space:]]|$)'; then
    break
  fi
  sleep 10
done
$TC get addresses | tee /tmp/nb-drills/addresses-after-reboot.txt
$TC service ext-netbird status | tee /tmp/nb-drills/service-after-reboot.txt
$K get nodes -o wide
netbird status --detail   # on <netbird-peer>
```

**Pass:** after reboot `wt0` returns with the same `NB_IP` (persisted identity),
`ext-netbird` is running, Kubernetes is Ready, the NAS peer is online in the
NetBird dashboard, and the machine config still has no `NB_SETUP_KEY`.
**Fail:** new NetBird IP/identity created after reboot, or ext-netbird not
running, or setup key still present in `config.json`.

### 4. Drill 4 — peer → Traefik hostPort 443 through `wt0`, and source IP

Run the capture in terminal A on the coordinator workstation:

```bash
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
netbird status --detail | tee /tmp/nb-drills/netbird-peer-status.txt
curl -vk --resolve "$DOMAIN":443:"$NB_IP" "https://$DOMAIN/" \
  -o /dev/null -w 'HTTP %{http_code} remote=%{remote_ip}\n' \
  | tee /tmp/nb-drills/curl-dashboard-by-domain.txt
curl -vk "https://$NB_IP/" -H "Host: $DOMAIN" \
  -o /dev/null -w 'HTTP %{http_code} remote=%{remote_ip}\n' \
  | tee /tmp/nb-drills/curl-dashboard-host-header.txt
# D8 no-domain Host behavior (expected 404 until N3 adds a bare-IP route):
curl -vk "https://$NB_IP/" \
  -o /dev/null -w 'HTTP %{http_code}\n' \
  | tee /tmp/nb-drills/curl-dashboard-bare-ip.txt
```

**Pass criteria:**

- `curl-dashboard-by-domain.txt` and `curl-dashboard-host-header.txt` show a
  Traefik/Authelia response (HTTP `302` to `/authelia` or `200`; **not** a
  timeout/000). A TLS warning on the scratch VM is acceptable unless the scratch
  domain certificate is valid; record the exact warning/subject.
- `curl-dashboard-bare-ip.txt` records the current D8 gap (expected `404`
  because the current IngressRoutes match `Host(<domain>)` only).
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

# Talos ingress firewall posture (grep; no yq dependency).
$TC get mc v1alpha1 -o yaml \
  | grep -E -A4 'kind: Network(DefaultAction|Rule)Config' \
  | tee /tmp/nb-drills/talos-ingress-firewall.txt \
  || echo "no Talos ingress firewall documents (default accept)"
$TC get nftableschain -o yaml \
  | grep -E 'tcp dport.*(443|50000)|policy' \
  | tee /tmp/nb-drills/nftableschain.txt || true
```

**Pass/fail and certSAN follow-up:**

- Dashboard responses must succeed (`302`/`200`) as in drill 4.
- Talos API over `$NB_IP` / `$DOMAIN`: record the exact result. If it fails with
  an x509 hostname/SAN error (`certificate is valid for ... not ...`), that
  confirms the finding 5 certSAN gap. Patch the scratch VM's certSANs, then
  re-test both endpoints:

```bash
# First inspect whether explicit certSANs already exist.
$TC get machineconfig v1alpha1 -o jsonpath='{.spec}' \
  | grep -n -A12 'certSANs:' || echo "no explicit certSANs (expected on fresh pack install)"

# On the expected fresh install (no explicit certSANs), add both names.
$TC patch machineconfig --mode=no-reboot \
  --patch "{\"machine\":{\"certSANs\":[\"$DOMAIN\",\"$NB_IP\"]}}"

# If explicit certSANs already existed, union them into the list above instead
# of replacing them (inspect first), then apply with --mode=no-reboot.
```

Re-run both `talosctl ... version` commands. **Pass:** `version` returns the
scratch node version over NetBird after the SAN union patch (and shows the
expected x509 error before it, if the gap is real). Record both outputs.

**Policy negative test (use the `blocked` peer or temporarily disable TCP 50000
on the second policy):**

```bash
# From a peer/group not allowed by the policy:
curl -vk --max-time 10 "https://$NB_IP/" -H "Host: $DOMAIN" \
  -o /dev/null -w 'HTTP %{http_code}\n' || true
talosctl --talosconfig <scratch-talosconfig> -e "$NB_IP" -n "$NB_IP" \
  --timeout 10s version 2>&1 || true
```

**Pass:** disallowed peer/port times out or is refused; restoring the policy
restores 443/50000 access. No `All` policy exists. Record exact timeout/error.

**OS-level resilience (optional, scratch VM only):** scale Traefik to zero and
confirm the dashboard fails while `talosctl -e $NB_IP version` still succeeds
(port 50000 is host-level, not Traefik). To test without kubelet:

```bash
TRAEFIK_DEPLOY=$($K -n naslos get deploy -l app.kubernetes.io/name=traefik \
  -o jsonpath='{.items[0].metadata.name}')
$K -n naslos scale deploy "$TRAEFIK_DEPLOY" --replicas=0
curl -vk --max-time 10 --resolve "$DOMAIN":443:"$NB_IP" "https://$DOMAIN/" \
  -o /dev/null -w 'HTTP %{http_code}\n' || true    # expected failure/timeout
talosctl --talosconfig <scratch-talosconfig> -e "$NB_IP" -n "$NB_IP" version
$K -n naslos scale deploy "$TRAEFIK_DEPLOY" --replicas=1

# Stronger but recoverable: stop kubelet on the scratch VM only.
$TC service kubelet stop
# From <netbird-peer>: dashboard should fail, Talos API over NetBird must work:
talosctl --talosconfig <scratch-talosconfig> -e "$NB_IP" -n "$NB_IP" version
# Restore the scratch VM after the test:
$TC service kubelet start    # or reboot the scratch VM
```

**Pass:** Talos API answers over NetBird while Traefik/kubelet are stopped;
`ext-netbird` stays up because it is a machined extension service depending only
on `cri`/network, not kubelet/Traefik. Restore kubelet before continuing.

### 6. Drill 6 (remaining) — disconnect, re-enrolment negative, cleanup

**Local disconnect test (delete the whole `ExtensionServiceConfig`):**

```bash
cat > /tmp/nb-drills/netbird-delete.yaml <<'EOF'
apiVersion: v1alpha1
kind: ExtensionServiceConfig
name: netbird
$patch: delete
EOF
$TC patch machineconfig --mode=no-reboot --patch @/tmp/nb-drills/netbird-delete.yaml
sleep 10
$TC read /proc/uptime
$TC get svc -o json | jq -s '[.[] | select(.metadata.id == "ext-netbird")] | length'
$TC get addresses | grep -w wt0 || echo "wt0 gone"
$TC service ext-netbird status 2>&1 || true
netbird status --detail   # on <netbird-peer>: NAS peer should go offline;
                          # management server keeps the peer entry (not deleted)
```

**Pass:** node uptime unchanged (no reboot), `ext-netbird` stops/service absent,
`wt0` disappears, peer shows offline in the dashboard while remaining listed
(no NetBird API token). Re-apply `/tmp/nb-drills/netbird-no-key.yaml` to restore
if further tests are needed; expected to reconnect with the persisted identity.

**Negative re-enrolment test (optional, after all other checks; destructive to
the NAS peer identity):** in the NetBird dashboard delete the NAS peer while
`NB_SETUP_KEY` is absent, then restart `ext-netbird`:

```bash
$TC service ext-netbird restart
sleep 20
$TC read /var/log/netbird/client.log | tail -100 \
  | tee /tmp/nb-drills/relogin-without-key.log
netbird status --detail   # on <netbird-peer>
```

**Expected:** headless client cannot re-register with an empty setup key
(login/SSO required; logs show the failure/interactive flow), and no new peer
appears. Then create a fresh one-off key, patch
`/tmp/nb-drills/netbird-config.yaml` with it, and confirm re-enrolment succeeds
(new peer/IP possibly). Record the exact log lines (redact keys) to prove N2's
"ask for a fresh key when re-enrolment is needed" behaviour.

**Cleanup / record:** leave the scratch VM usable; either delete the
`ExtensionServiceConfig` again or leave it configured for N1/N2 repeat drills
(record which). Never carry a real setup key into the PR; summarize each drill
in `docs/netbird.md` findings 4–7 with command outputs (redacted) and
PROVEN/REFUTED verdicts.
