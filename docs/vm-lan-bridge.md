# VM LAN bridge (`FR-VMT-04`) — design, implementation and runbook

**Status:** phases 1–3 implemented in **0.10.0** — attach plumbing (chart
`virt.lanBridges` allow-list + `naslos-vmd-bridge-conf` ConfigMap, vmd
`qemu-bridge-helper` bridge netdev + stable MAC, `bridges`/`lanReady`
capabilities, `/dev/net/tun` probe with a pod-local `emptyDir` `/dev/net` + `mknod` fallback only when bridges are configured), model/API/UI
(`NetMode::Lan`, `NetSpec.nic` naming the bridge, `422`/`409`/`503` validation,
wizard selector/bridge picker/MAC/isolation and restart warnings, list/detail
`LAN via <bridge>`) and the optional installer pack member +
`docs/installer-contract.md` §1.1.1. Phase 4 (option C) is docs-only in §6;
phase 5 hardening and §5.2 vhost-net are out of scope. The **live drill is
owed** (operator/hardware-gated per §11): `docs/spec.md` now carries the
accepted FR-VMT-04/04a–d text and keeps FR-VMT-04e's acceptance drill `[OPEN]`.
The design document below is kept current; the initial "nothing implemented"
spike notes are historical.

This document answers one question: **how does a Naslos VM get its own address
on the physical LAN without bricking a single-NIC node that is managed remotely?**
It records the platform evidence, the topology options, the safe rollout, the
supervisor attach mechanism, the installer/UI surface, the security consequences
and the drill that has to pass before FR-VMT-04e can leave `[OPEN]`.

Production node facts used below (no identifiers): one bare-metal Talos v1.14.7
node, a single uplink NIC carrying the node's only management address, installed
by DHCP with an auto hostname (see [`deployment.md`](deployment.md#day-2-network-changes-fr-net)
and [`installer-contract.md`](installer-contract.md) §1.1). The installer contract
and the hand-managed VM bootstrap both describe a single `machine.network.interfaces`
entry with `dhcp: true`.

---

## 1. What exists today

| Piece | State | Reference |
| --- | --- | --- |
| VM networking | NAT (QEMU slirp) + port forwards, or LAN via a pre-existing host bridge (implemented 0.10.0) | `rust/vmd/src/args.rs`, `docs/virtual-machines.md#networking` |
| Wire model | `NetSpec { mode: Nat\|Lan, forwards, nic?: String }`; `nic` names the bridge | `rust/vmd/src/model.rs` |
| API/UI | LAN validation (`422`/`409`/`503`), `bridges`/`lanReady` capabilities, wizard selector/bridge picker/MAC/warnings, `LAN via <bridge>` list/detail | `rust/api/src/server/virt.rs`, `ui/src/lib/components/VmWizard.svelte`, `VmDetail.svelte` |
| Wire schema for a LAN mode | DM-7 `net.mode` accepts `nat` or `lan`, plus optional `net.nic` (the bridge name) | `docs/spec.md` DM-7 |
| vmd pod | privileged, `hostNetwork`, `/dev` + `/var/mnt` + `/sys` mounts, no RBAC; no new host mount/privilege for LAN (non-empty `virt.lanBridges` adds a pod-local `emptyDir` mounted at `/dev/net`) | `charts/naslos/templates/virt-deployment.yaml` |
| vmd run namespace | PSA `privileged` | `charts/naslos/templates/namespace.yaml:30-44` |
| MAC | stable per VM name, `52:54:00:xx:xx:xx` (locally administered), on the QEMU device in both modes | `rust/vmd/src/args.rs`, `ui/src/lib/vmMac.ts` |
| Bridge in machine config | default install path has none (opt-in only); optional pack member `machine-config/vm-lan-bridge.yaml` (option A/B) + §6 runbook (option C) | `bootstrap/installer/vm-lan-bridge.yaml`, `bootstrap/vm/naslos-vm.yaml:25-28` |
| Host firewall | off by default; hostNetwork pods are exempt from pod NetworkPolicy | `charts/naslos/values.yaml`, `docs/iscsi.md:63-70` |

So the product already carries the *shape* of LAN mode (DM-7 has `mode: "lan"`
and `nic`) and deliberately carries none of the machinery.

---

## 2. Why this cannot be a quiet VM patch

To give a guest an address on the LAN, the guest's tap must be in the same L2
broadcast domain as the LAN. On a Linux host that means a bridge containing the
uplink. Creating a bridge is cheap; **moving the node's own IP onto it is the
risk**, because on this node the uplink is also the only path to:

- the Talos API (`:50000`) — which is how `talosctl`, and Naslos's own API pod,
  manage the node;
- the Kubernetes API (`:6443`) and kubelet (`:10250`);
- Traefik's hostPort `80/443`, i.e. the only UI listener;
- the agent (`:9090`) and vmd (`:9091`) listeners, which are hostNetwork.

There is no second path in, no serial console assumption and no IPMI contract in
this repo. A bridge that fails to come up, a DHCP client that does not renew, or
a bridge MAC that gets a different lease all produce the same outcome: the node
is running but unreachable, and the only recovery is physical console, a serial
console, or a maintenance-mode boot.

That is the whole reason FR-VMT-04 is scoped as its own release, and it is why
the options below are ordered by *how much of the node's own addressing they
touch* — the preferred option touches none of it.

---

## 3. Talos platform: `BridgeConfig` and multi-document network config

Talos v1.14 has first-class bridge support as a **separate machine-config
document**, not as a nested field under `machine.network`:

```yaml
apiVersion: v1alpha1
kind: BridgeConfig
name: br0                 # the bridge link (interface) to create
links:                    # member links; aliases allowed
  - eth0
stp:
  enabled: false          # see §6.2 — STP costs ~30 s of forwarding delay
vlan:
  filtering: false
up: true
mtu: 1500                 # optional; defaults to the system MTU
addresses:                # optional; static addressing on the bridge
  - address: 192.0.2.10/24
routes:
  - gateway: 192.0.2.1
# hardwareAddr: aa:bb:cc:dd:ee:ff   # optional MAC override — see §6.3
```

Sources: [BridgeConfig reference](https://docs.siderolabs.com/talos/v1.14/reference/configuration/network/bridgeconfig),
[Bridge (concept + example)](https://docs.siderolabs.com/talos/v1.14/networking/logical/bridge).

The important properties for this design:

1. **`addresses` is optional.** A `BridgeConfig` with no `addresses` creates a
   pure L2 bridge — exactly what a VM bridge should be when the node's own
   address must not move.
2. **DHCP is a separate document.** Pair the bridge with
   `DHCPv4Config { name: br0 }` to run the DHCP client on the bridge instead of
   on the physical link. Source:
   [Dynamic addressing (DHCP)](https://docs.siderolabs.com/talos/v1.14/networking/configuration/dynamic).
3. **Explicit link config disables default DHCP.** "Once any explicit link
   configuration is applied, the default DHCP behavior is disabled, and DHCP must
   be explicitly enabled on the desired link(s)." (same page). The legacy
   `machine.network.interfaces` entry for the uplink and the new documents are
   mixed *only if they do not conflict* — an uplink configured `dhcp: true`
   while it is a bridge member is exactly that conflict
   ([multi-doc network config epic](https://github.com/siderolabs/talos/issues/10925)).
   This mirrors FR-NET-06's rule that a legacy interface entry is removed in the
   same patch.
4. **The bridge gets a MAC from its ports, but which one is a kernel detail.**
   A Linux bridge uses a port MAC (by default the numerically lowest), which is
   usually the uplink's — but "usually" is not a lease guarantee, so pin it with
   `hardwareAddr` (§6.3) instead of relying on the default.
5. **A VLAN sub-interface can be a bridge member.** The members are links, and
   links include VLANs — Sidero's own discussion shows `br0` over `eth0.1102`
   and a bridge over `eth0` in one config
   ([discussion #11713](https://github.com/siderolabs/talos/discussions/11713)).
   This is the basis of option B below.
6. **This is the sanctioned KubeVirt-on-Talos pattern.** Sidero's own KubeVirt
   guide tells operators to put the node NIC into bridge mode before handing a
   bridge to VMs via Multus
   ([Install KubeVirt on Talos](https://docs.siderolabs.com/talos/v1.14/advanced-guides/install-kubevirt)).
   Naslos does not use KubeVirt, but the machine-config shape is the same and
   does not require KubeVirt to be installed.
7. **`KubeNodeConfig.nodeIP.validSubnets`** must cover the address the kubelet
   picks. Today the installer writes the node's /24 there, so a bridge that keeps
   the node inside that /24 needs no kubelet change; a bridge that moves it to a
   different subnet does ([KubeNodeConfig reference](https://docs.siderolabs.com/talos/v1.14/reference/configuration/kubernetes/kubenodeconfig),
   [Multihoming](https://docs.siderolabs.com/talos/v1.14/networking/multihoming)).
   This is FR-NET-06's existing rule, reused verbatim.

Verification resources: `talosctl get links`, `get addresses`, `get routes` show
the bridge and the member's state ([Networking resources](https://docs.siderolabs.com/talos/v1.14/learn-more/networking-resources);
the `LinkStatus` output with `br0 … bridge` and the member `eth0` is shown in the
KubeVirt guide).

---

## 4. Topology options

Ordered by risk. The point of listing all three is that **the cheapest-to-ship
option is not the safest one**, and the spec should not force the risky path.

### A. Bridge a second physical NIC (recommended for the first release)

```
  +---------------------- node ----------------------+
  |  eth0  = management (unchanged, DHCP reservation)|
  |  eth1  --> br1 (no address) --> VM taps          |
  +--------------------------------------------------+
                       |                    |
                    LAN switch          LAN switch (same L2/DHCP scope)
```

- **Node addressing: untouched.** No `try`-mode gamble, no lease change, no
  kubelet nodeIP change, no `certSANs` work. API/UI stay reachable no matter
  what happens to `br1`.
- Guests get a real DHCP lease from the LAN router because `br1` is the LAN.
- Cost: a second NIC. The production node's hardware is not a given; the
  capabilities probe must report the physical NIC list (it already does, via
  `/sys/class/net`, `rust/vmd/src/capabilities.rs:54-74`).
- This is also the only configuration that can be drilled safely on hardware the
  operator owns, which is why [`vm-parity.md`](vm-parity.md#lan-bridge-fr-vmt-04)
  already says the release needs "a live drill on a node with a second physical
  NIC".

### B. Bridge a VLAN sub-interface of the single uplink (recommended for single-NIC)

```
  eth0 (management, unchanged)
   └── eth0.20 (VLAN 20) --> br0 (no address) --> VM taps
                 |
        switch trunk port, router has a DHCP scope on VLAN 20
```

- **Node addressing: untouched** as well — `br0` carries no address; the node
  keeps its DHCP lease on `eth0`.
- Guests are on the LAN (a VLAN of it) and get a lease from the router's scope
  for that VLAN. The acceptance test in §11 is satisfied *if* the router serves
  that VLAN.
- Guarantees L2 separation between guest traffic and the node's management
  traffic, which option C cannot give (see §9).
- Cost: a trunk-capable switch and one extra DHCP scope; the operator must know
  which VLAN. Wrong VLAN = guests with no address, but **the node stays up**, so
  the failure is debuggable from the UI.
- Requires a `VLANConfig` (`name: eth0.20`, `vlanID: 20`, `parent: eth0`,
  [VLANConfig reference](https://docs.siderolabs.com/talos/v1.14/reference/configuration/network/vlanconfig))
  plus `BridgeConfig.links: [eth0.20]`
  ([discussion #11713](https://github.com/siderolabs/talos/discussions/11713) is
  the worked example). Talos creates `eth0.20` from the VLAN config; the bridge
  references it by name, and the bridge document itself carries no address.

### C. Bridge the primary uplink (flat LAN, node IP moves to `br0`)

```
  eth0 (no address) --> br0 (node IP + VM taps)
```

- This is what the pre-0.10.0 FR-VMT-04 text described ("re-addresses the
  node's primary interface") and what the KubeVirt guide does.
- It is the only option that works with **no** second NIC and **no** VLAN, i.e.
  a plain flat home LAN. It is also the only one with a hard lockout failure mode.
- Requires: `BridgeConfig` (addresses **or** `DHCPv4Config`), removal of the
  legacy `machine.network.interfaces` uplink entry, an STP decision, a MAC/lease
  decision, and a console-backed rollout (§6).

### Recommendation

Ship **A and B in the same release** (both are "a bridge that is not the
management link"), and ship **C as an explicitly labelled high-risk variant**
that requires a console-access acknowledgement in the runbook — not as the
default path, and not as the only path. The spec text in §14 is written so that
"a `BridgeConfig` host bridge" does not imply "the node's address moves".

---

## 5. How vmd attaches a VM to the bridge

vmd is already `privileged: true`, `hostNetwork: true`, with `/dev` and `/sys`
mounted. That makes the attach mechanism a *design* choice, not a capability
scramble. Three candidates:

### 5.1 QEMU `-netdev bridge` + `qemu-bridge-helper` (recommended)

```text
netdev: bridge,id=net0,br=br0,helper=/usr/lib/qemu/qemu-bridge-helper
device: virtio-net-pci,netdev=net0,mac=<stable name-derived MAC>
```

- The helper creates the tap and attaches it to the bridge; QEMU never touches
  netlink itself.
- **Deny-by-default ACL:** `/etc/qemu/bridge.conf` must contain `allow br0`;
  without the file (or without the entry) the helper refuses. This gives a second
  gate that does not depend on vmd's own validation:
  [Debian qemu-system(1)](https://manpages.debian.org/bookworm/qemu-system-common/qemu-system.1)
  (`-netdev bridge,id=id[,br=bridge][,helper=helper]`; default helper
  `/usr/lib/qemu/qemu-bridge-helper`, default bridge `br0`),
  [Guix cookbook](https://guix.gnu.org/cookbook/en/html_node/Network-bridge-for-QEMU.html)
  ("The `bridge.conf` … the default is to deny all"),
  [Mike42, Debian 10](https://mike42.me/blog/2019-08-how-to-use-the-qemu-bridge-helper-on-debian-10).
- The helper ships in **`qemu-system-common`** on Debian, which the vmd image
  already pulls in as a dependency of `qemu-system-x86`. No new package is
  expected, but the image must ship `/etc/qemu/bridge.conf` (or mount it as a
  ConfigMap) — the drill item is to prove the helper is present at
  `/usr/lib/qemu/qemu-bridge-helper` (`/usr/libexec/...` on RHEL-family bases).
- **setuid is not required here** because QEMU already runs as root in the
  privileged pod; setuid is only the mechanism for *unprivileged* QEMU
  ([Mike42](https://mike42.me/blog/2019-08-how-to-use-the-qemu-bridge-helper-on-debian-10),
  [OpenWrt qemustart notes](https://git-03.infra.openwrt.org/openwrt/openwrt/plain/scripts/qemustart)).
  If the pod ever drops `privileged`, setuid/CAP_NET_ADMIN on the helper becomes
  the alternative — and that is a worse posture than the current one.
- **Needs `/dev/net/tun`** in the pod. `/dev` is already mounted
  HostToContainer, so the device node is visible **if the host has one**; the
  tun/tap driver is the interface behind it
  ([kernel TUN/TAP doc](https://docs.kernel.org/networking/tuntap.html)).
  Talos ≥1.8 changed runc's default device allow-list
  ([Talos 1.8 notes](https://docs.siderolabs.com/talos/v1.8/getting-started/what%27s-new-in-talos));
  a **privileged** container is not affected by that change. When
  `virt.lanBridges` is non-empty the chart mounts a pod-local `emptyDir` over
  `/dev/net`; that mount **shadows any host `/dev/net/tun`**, so the node is
  absent inside the pod even when the host provides one. vmd therefore creates
  `/dev/net/tun` there with `mknod c 10 200` (privileged has `CAP_MKNOD`), LAN
  readiness depends on that `mknod`/open succeeding, and the host `/dev` is
  never written. With no configured bridge (the default), capabilities do not
  mount or touch `/dev/net` at all.
- Costs: no vhost-net acceleration on this backend. For a NAS appliance that is
  acceptable; if a future need appears, 5.2 is the escape hatch. Flag it as an
  open question (§13) rather than pretending the backend is free.

### 5.2 vmd creates the tap itself, QEMU gets `-netdev tap` + `vhost=on`

- vmd (root, NET_ADMIN) opens `/dev/net/tun`, `TUNSETIFF` a tap, attaches it to
  the bridge, then passes it to QEMU by fd:
  `-netdev tap,fd=N,ifname=<tap>,script=no,downscript=no,vhost=on`
  paired with the existing `-device virtio-net-pci,netdev=net0,mac=<stable MAC>`.
- **The tap name must fit `IFNAMSIZ` (16 bytes including the NUL terminator, so
  15 usable characters).** It is derived from the VM name, never built by
  concatenation: `nt-` plus the first 12 lowercase hex characters of
  `sha256(vm name)` — exactly 15 characters, bounded, and collision-resistant
  for any DNS-1123 name up to 63 characters. A `naslos-tap-<vm>` prefix would
  leave 4 characters for the name, so `chromium-1` and `chromium-2` would both
  truncate to `naslos-tap-chro`: the second `TUNSETIFF` fails or the VM attaches
  to the wrong device. The name is a debugging label only (see next point), so a
  short opaque form costs nothing. Omitting `ifname` and letting QEMU choose a
  `tapN` also works, but then the tap is not identifiable per VM in
  `bridge link show`.
- **The guest MAC lives on the `-device`, not on the tap.** QEMU's virtio-net
  device presents the stable MAC to the guest over the fd; the tap's own address
  is irrelevant to guest traffic. Setting the MAC on the tap (the macvtap
  mistake) is neither needed nor wanted here: a host-side filter keyed to the
  tap's MAC is exactly what dropped unicast in the removed draft.
- Advantages: vhost-net, no helper, no `/etc/qemu/bridge.conf`, a stable tap name
  visible for debugging.
- Cost: netlink code in the supervisor (new unsafe-ish surface in the one process
  we treat as the trusted QEMU parent). `docs/spec.md` FR-VMT-04 already forbids
  reviving the macvtap path unchanged.
- This is the right Phase-4 optimisation **only if** the drill shows the helper
  path is too slow. Do not start here.

### 5.3 macvtap — rejected, permanently

Already documented in FR-VMT-04 and [`vm-parity.md`](vm-parity.md#lan-bridge-fr-vmt-04):
the removed probe created a throwaway macvtap on `lo` (false negative) and the
device was created without the guest's stable MAC, so macvtap's ingress filter
dropped unicast. Additional reasons not to revisit it: macvtap on a physical NIC
cannot do guest-to-guest L2 on the same host, it conflicts with the host sharing
the same NIC, and it bypasses the bridge ACL entirely.

### 5.4 Capabilities, PSA and security review

- **No new capability is needed for 5.1.** The pod is already `privileged`
  (`charts/naslos/templates/virt-deployment.yaml`); NET_ADMIN and the device
  cgroup access to `/dev/net/tun` come with it. That is stated as a fact, not a
  justification: this feature adds a **new data path**, not a new privilege.
- **If vmd is ever un-privileged**, LAN mode needs `NET_ADMIN` + a `/dev/net/tun`
  device plugin. PSA `baseline` forbids `NET_ADMIN` — the chart already says so
  for VPN sidecars (`charts/naslos/templates/namespace.yaml:53-55`,
  `charts/naslos/values.yaml` `naslos-apps-priv` rationale) — so a baseline vmd
  is impossible for LAN mode without the privileged namespace. Keep vmd where it
  is.
- **R-034 still holds:** hostNetwork only; no host PID/IPC, no service-account
  token, no VNC port on the LAN. LAN mode does not change that. The tap's fd is
  the only new kernel object the supervisor holds.
- **The bridge name must never come from the request body unvalidated.** vmd must
  take the allow-list from chart values (`virt.lanBridges`), not from the API
  payload; `NetSpec.nic` is a *selector* that must equal an entry in that list.
  Validation: 1–15 chars, `[a-z][a-z0-9._-]*`, no `/`, no `..`, no leading `-`,
  plus the allow-list membership check. SEC-1 (no unvalidated string reaches
  `exec`) applies to the `br=` argument exactly as it does to every other argv.
- **The helper's ACL is the backstop.** Even if vmd's validation regressed,
  `bridge.conf` can only allow the configured bridge, so a forged name yields
  "Operation not permitted" rather than a tap on the wrong segment.

---

## 6. Safe rollout on a remote single-NIC node

Applies to option C (and to anyone who chooses C on purpose). Options A and B
skip §6.1–6.3 entirely because they do not move the node's address.

### 6.1 `--mode=try` is a guard, not a parachute

Talos applies a machine-config change to the running node without a reboot, and
`--mode=try` reverts it automatically after a window unless another config update
lands:

- "`--mode=try`: change is applied immediately … and reverts it automatically in
  1 minute if no configuration update is applied"
  ([Edit Machine Configuration](https://docs.siderolabs.com/talos/v1.14/configure-your-talos-cluster/system-configuration/editing-machine-configuration)).
- The window is set with `--timeout` (default `1m0s`) on `apply-config`/`patch`
  ([talosctl reference](https://docs.siderolabs.com/talos/v1.14/reference/cli)).
- The documented purpose is exactly this lockout: "As API access requires network
  connection, `--mode=try` can be used to test the configuration with automatic
  rollback to avoid losing network access to the node"
  ([Networking resources](https://docs.siderolabs.com/talos/v1.14/learn-more/networking-resources)).
- Confirming is "another configuration update" — any subsequent apply. Naslos's
  existing FR-NET-03 pattern is the model: apply with `try`, verify at the target
  address inside the window, then confirm with a genuinely different update
  (`docs/spec.md` FR-NET-03, `docs/deployment.md#guard-windows-and-re-pointing`).

Two honest limits that the runbook must state:

1. The revert timer runs **on the node**, so losing the client does not cancel it
   — but it reverts *the config the node is running*. It does not recover a node
   that reboots into a broken config, or one whose network controller cannot
   reconcile back to the old link.
2. `try` does **not** survive a reboot into a bad config. Never reboot between
   apply and confirmation.

### 6.2 Preconditions (all of them, in writing)

- **Console access is a hard requirement.** Physical keyboard/display, a serial
  console, or a documented IPMI/BMC path. Without one, option C is not
  permitted; use A or B. This is the same posture the optional Cilium host
  firewall already takes ("keep it off unless you have console access",
  `docs/deployment.md:97-99`).
- **A saved copy of the current machine config**:
  `talosctl get machineconfig v1alpha1 -o jsonpath='{.spec}' > previous.yaml`
  (documented in the edit-config page above), plus the install-time config from
  `bootstrap/vm/controlplane.yaml` and the installer recovery ZIP
  (`docs/operations.md#network-recovery`).
- **The maintenance ISO for the node's schematic** at hand
  (`factory.talos.dev/image/<schematic>/<talos-version>/metal-amd64.iso`), so a
  bricked config can be replaced from outside the OS.
- **STP off.** A single-uplink bridge cannot loop. With `stp.enabled: true` the
  bridge spends the listening/learning delay (~30 s with defaults) not
  forwarding, which can consume most of a 60 s `try` window and make a *good*
  config look broken. `stp.enabled: false` for a one-member bridge; keep STP on
  only for the multi-member bridges `BridgeConfig` supports.
- **A widened try window.** `--timeout 5m` for the first attempt: DHCP + bridge
  bring-up + kubelet reaction easily exceeds 60 s on a slow switch port.
- **Nothing else in flight.** No pending FR-NET change, no system upgrade
  (`409` rules in FR-NET-02), and the API's own network watchdog is not mid-record.

### 6.3 DHCP vs static, and the MAC/lease question

The node address today comes from DHCP (installer contract §1.1; the VM
bootstrap comment says to keep it stable "with a DHCP reservation instead" of a
VIP). Moving the address to `br0` therefore has two variants:

| | DHCP on `br0` | Static on `br0` |
| --- | --- | --- |
| Documents | `BridgeConfig` (no `addresses`) + `DHCPv4Config{name: br0}` | `BridgeConfig.addresses` + `routes` |
| Address changes if… | the lease is not the same | never (operator-chosen) |
| Risk | lease identity (below) | typo in address/gateway = instant lockout; needs `try` |
| Kubelet | fine if inside `validSubnets` | same |
| Recommended for | flat LAN with a router that honours reservations | nodes with fixed addressing policy |

**The lease follows the client identifier, not the interface name.** Talos's
DHCP client identifier defaults to `mac` (`clientIdentifier: mac`), with `duid`
as the alternative ([Dynamic addressing](https://docs.siderolabs.com/talos/v1.14/networking/configuration/dynamic)).
A Linux bridge adopts the MAC of its port, so `br0` over `eth0` normally
presents `eth0`'s MAC and the router re-offers the *same* lease — that is the
property the rollout depends on. Pin it explicitly with
`BridgeConfig.hardwareAddr: <eth0's MAC>` so it does not depend on bridge-MAC
inheritance behaviour, and confirm it *before* the change:

```bash
talosctl -n <node-ip> get links -o yaml | grep -A2 'id: eth0'   # HW addr
# router: the existing reservation/lease is keyed to that MAC
```

If the bridge ends up with a different MAC, expect a **new lease and a new
address**: the UI loses its DNS target, the API's Talos endpoints
(`bootstrap/vm/talosconfig`, `naslos-talosconfig` Secret) point at the old IP,
and `certSANs` may not cover the new one. That is a recoverable-but-ugly
outage, not a brick — but it must be in the runbook, and the preflight must
print the expected MAC and the reservation that matches it.

### 6.4 Rollout sequence (option C)

```bash
# 0. Preflight (read-only). Record node IP, MAC, lease, gateway, current config.
talosctl -n <node-ip> get links,addresses,routes
talosctl -n <node-ip> get machineconfig v1alpha1 -o jsonpath='{.spec}' > previous.yaml

# 1. Build the patch: BridgeConfig (DHCP) + DHCPv4Config + delete the legacy
#    machine.network.interfaces entry for the uplink. One patch, one apply:
#      - apiVersion: v1alpha1 / kind: BridgeConfig / name: br0
#        links: [<uplink>] / stp: {enabled: false} / hardwareAddr: <eth0 MAC>
#      - apiVersion: v1alpha1 / kind: DHCPv4Config / name: br0
#      - machine.network.interfaces: []  (or the entry removed)
#    Confirm with `talosctl validate` / `--dry-run` first.

# 2. Apply with a guard, from a workstation that is NOT the node:
talosctl -n <node-ip> patch machineconfig --mode=try --timeout 5m -p @bridge-patch.yaml

# 3. Inside the window, from another LAN host: is the node still there?
#    (the same address, because the MAC/lease did not change)
talosctl -n <node-ip> get links | grep -E 'br0|bridge'
curl -sk https://<naslos-url>/api/health

# 4. Confirm with a genuinely different update (FR-NET-03 pattern), e.g. the
#    certSANs union patch the network surface already uses. Do NOT reboot.

# 5. Only then: wait for the bridge to be forwarding, attach a test VM.
```

Revert if any step fails: `talosctl apply-config --mode=no-reboot -f previous.yaml`
(and if the Talos API is gone, the console/ISO path in
`docs/operations.md#network-recovery`).

---

## 7. Chart and installer-contract impact

### 7.1 Is this opt-in per node?

**Yes, and it must stay opt-in.** The default install path is "DHCP interface,
NAT-only VMs"; a bridge is a node-level network decision. Concretely:

- `virt.lanBridges: []` in `charts/naslos/values.yaml` (chart default empty), a
  list of bridge-name **strings** the supervisor is allowed to use. Empty means
  LAN mode is refused with a clear `409`/`422` and the UI disables the option.
  (The `{name, mtu?}` sketch was dropped: capabilities report the live bridge
  MTU from sysfs and no code path would consume a declared value.)
  A non-empty list renders the `naslos-vmd-bridge-conf` ConfigMap
  (`/etc/qemu/bridge.conf`, one `allow <name>` per entry) and passes
  `VMD_LAN_BRIDGES` to vmd; the empty default renders neither. The production
  and installer overlays keep `lanBridges: []`.
- The bridge itself is **not** created by the chart or by vmd. Talos owns links
  (FR-VMT-04: "the bridge is created by a Talos `BridgeConfig` … not by vmd"),
  and FR-NET-01 already says bridge links are not editable from Settings →
  Network. So the bridge is a machine-config artefact, delivered either by the
  installer (below) or by the documented day-2 runbook.

### 7.2 Installer contract

The contract currently states that `machine-config/naslos-installer.yaml.tmpl`
"contains **exactly three** engine placeholders that MUST be substituted"
(`docs/installer-contract.md` §1.1: `{{NODE_SUBNET}}`, `{{INSTALL_DISK}}`,
`{{INTERFACE}}`). Adding a fourth placeholder to that file would break a stated
MUST for a feature that most installs do not want.

Recommended shape (a contract amendment, not a breaking `formatVersion` bump):

1. **Keep the template and its three placeholders unchanged.** A default install
   stays byte-for-byte what it is today.
2. **Add an optional pack member** `machine-config/vm-lan-bridge.yaml` (patch
   documents only: `BridgeConfig`, optional `DHCPv4Config`/`VLANConfig`, the
   legacy-interface removal) that the installer engine applies **only when the
   operator opts in** in the wizard. It needs the NIC name (and the VLAN id for
   option B); the engine already detects the NIC for `{{INTERFACE}}`, so the same
   detection feeds this file. Its checksum goes into `metadata.json` like every
   other member.
3. **Document it in §1.1** as an optional member with its own inputs, and add the
   "never apply it silently / never on a node without console access" rule. The
   installer's "unknown member is ignored" tolerance means a pack carrying this
   file still installs on an older engine; an engine that wants to use it must
   read the doc, which is the contract's job.
4. `values-installer.yaml` (and the engine override list in §7.6) gain nothing:
   the bridge is not a chart value, it is a machine-config patch. `virt.lanBridges`
   *is* a chart value, so if the installer ever wants to pre-enable LAN mode it
   sets it there — but the recommended default is operator-set after install.
5. **Upgrade note:** enabling a bridge is a node-level network change and must
   never ride along with a routine `make install-vm`/web upgrade. The web
   upgrader patches Talos pins and certSANs; it must not touch link documents.

### 7.3 Fresh-install rule

Per `AGENTS.md`, every fix must live in the declarative install path. The bridge
is no exception: the runbook in §6.4 and the optional pack member are the
declarative path, and the chart's `virt.lanBridges` + vmd image (`bridge.conf`,
helper) land in the images built at install time. A bridge created by a one-off
`talosctl` call and not recorded in the pack/runbook is an incomplete change.

---

## 8. API, model and UI surface

Minimal, consistent with what already exists.

### 8.1 Model (`rust/vmd/src/model.rs`)

```rust
pub enum NetMode { #[default] Nat, Lan }

pub struct NetSpec {
    pub mode: NetMode,
    pub forwards: Vec<PortForward>,      // MUST be empty when mode == Lan
    pub nic: Option<String>,             // bridge name, must be in virt.lanBridges
}
```

Validation (mirrors `validate_vm` at `rust/vmd/src/model.rs:243`):

- `mode: lan` **requires** `nic`. `mode: nat` **forbids** `nic`: a request that
  carries one is rejected (`422`), not silently ignored, and a mode switch to
  `nat` clears the stored `nic`. Forbidding rather than ignoring is what stops a
  leftover value from meaning nothing today and a bridge tomorrow.
- `mode: lan` with non-empty `forwards` → `422` ("port forwards are not
  available in LAN mode; the guest listens on its own LAN address").
- `nic` must be in the supervisor's allow-list *and* present as a bridge link
  (`/sys/class/net/<nic>/bridge` exists, kind `bridge`); otherwise `409` with a
  message naming the configured bridges.
- The API applies the same rules before pushing (FR-VMT-02: server-side
  validation before any host change), so the UI gets a useful error and vmd is
  still the backstop.

### 8.2 Capabilities (`GET /api/virt/capabilities`)

Add, backward-compatibly:

```json
{ "bridges": [{ "name": "br0", "members": ["eth0.20"], "mtu": 1500, "up": true }],
  "lanReady": true }
```

`bridges` is the intersection of "configured in `virt.lanBridges`", "exists as
a bridge in `/sys/class/net`", and "allowed by `/etc/qemu/bridge.conf`".
`lanReady` is `!bridges.is_empty()`, `qemu-bridge-helper` executable and
`/dev/net/tun` usable (with the pod-local `/dev/net` `mknod` fallback only when bridges are configured). The UI uses it to
enable the LAN option instead of failing at save time. (The field is additive,
so an older UI ignores it; the API proxy in `rust/api/src/vmd.rs` carries the
same struct fields with `serde(default)`.)

### 8.3 UI (`ui/`)

- **Wizard** (`VmWizard.svelte`): a NAT | LAN selector per VM NIC. LAN is
  disabled with a reason when `lanReady` is false ("no bridge configured on this
  node — see docs/vm-lan-bridge.md"). Selecting LAN hides/disables the port
  forward table, shows the bridge picker (from `capabilities.bridges`), and shows
  the VM's MAC in monospace with a "add a DHCP reservation for this MAC" hint.
- **Create/edit warning** (must be explicit, not a tooltip): "A LAN VM is a peer
  on your physical network. It is not behind Authelia or Traefik, it can reach
  other LAN hosts, and anything listening on this NAS at L2/L3 is reachable from
  it."
- **Detail/list**: `LAN via br0` (not `LAN on <nic>` — the NIC is a member of the
  bridge, not the bridge). Show the guest MAC so the operator can find the lease
  in the router; Naslos cannot see guest leases itself (see §13).
- Switching mode recreates the QEMU process (same rule as `secureBoot`,
  FR-VMT-12) and therefore restarts the VM; the UI must say so before saving.
- Mode changes are audited like every other VM mutation (FR-RBAC/FR-AUD).

### 8.4 spec/DM impact

DM-7 already carries `"mode": "nat"|"lan"` and `"nic"?`, so **no data-model
change**. FR-VMT-02's "the NAT-only network mode" validation clause and
FR-VMT-04 are the two normative texts that change (§14).

---

## 9. Firewall and isolation

This is the part that makes the feature a security decision, not a checkbox.

| Boundary | NAT today | LAN mode |
| --- | --- | --- |
| Guest → LAN hosts | only via node port forwards | **direct, full L2/L3 reach** |
| LAN → guest | only forwarded ports on the node | **direct, any port** |
| Guest → NAS UI/API | via host forwards | forwarded ports are not used; the guest reaches `:443` on the node directly as any LAN host does (still Authelia-gated) |
| Guest → agent `:9090` / vmd `:9091` | not reachable (slirp) | **reachable as a LAN peer** (bearer token + TLS are the only control) |
| Guest → Talos `:50000`, kube `:6443`, kubelet `:10250` | not reachable | **reachable as a LAN peer** |
| Guest ↔ guest | isolated (separate slirp) | **same segment, fully connected** |
| Guest L2 attacks (ARP/ND spoof, DHCP starvation, broadcast flood) | impossible | **possible against the node's management traffic on option C** |

Consequences:

- **`hostNetwork` + pod NetworkPolicy is not a boundary.** The chart already
  documents this for the agent and vmd ("host-network pods are exempt from
  pod-level NetworkPolicy, so this records the intent … the bearer token + TLS
  channel are the actual enforcement",
  `charts/naslos/templates/networkpolicy.yaml:108-112`; same caveat in
  `docs/iscsi.md:63-70`). A LAN guest is therefore a new source of traffic to
  every hostNetwork listener.
- **Options A and B are materially safer than C** for exactly this reason: the
  guest segment is not the management segment, so ARP/ND spoofing and broadcast
  floods reach the bridge, not the node's management path. If the operator has a
  VLAN-capable switch but a single NIC, B is the right answer.
- **`networkPolicy.cilium.hostFirewall` is the lever, and it is currently off.**
  Its values comment says to keep it off without console access
  (`charts/naslos/values.yaml:1102-1112`, `docs/deployment.md:97-99`). For a node
  that enables LAN mode, the documented posture should be: enable the host
  firewall, keep `hostFirewallAdminCIDR` to the management subnet, and exclude
  the guest DHCP range from anything but the ports the guests are meant to use.
  That is a **recommendation to evaluate**, not a promise: the host firewall is
  its own release-risk surface.
- **Never route guest traffic through Traefik/Authelia.** A LAN VM is not an app;
  it gets no `IngressRoute`, no domain, no certificate. The docs must say so, or
  operators will expect "expose my VM's web UI" to be a Naslos feature.
- **DNS:** a LAN guest uses the router's DNS, not Naslos's discovery. The
  instance's local domain resolves only if the LAN resolver knows it — same as
  any other LAN client.

---

## 10. Phased plan

Each phase is independently shippable and independently revertible.

| Phase | Work | Ships as | Gate to next phase |
| --- | --- | --- | --- |
| 0 — Evidence | Read-only probes: bridge inventory in `/sys/class/net`, `/dev/net/tun` presence, helper path in the image, `talosctl get links` on the node. No behaviour change. | a docs appendix update | every §6.2 precondition observable on the node |
| 1 — Attach plumbing | vmd image ships `/etc/qemu/bridge.conf` (or a ConfigMap), capabilities report `bridges`/`lanReady`, `virt.lanBridges` value, allow-list validation in vmd. LAN still refused (`lanReady` false on every current node). | chart + image bump, no network change | image builds, `helm lint`, unit tests for the allow-list |
| 2 — Model/API/UI | `NetMode::Lan`, `NetSpec.nic`, validation, wizard/edit/detail, audit, mode-change restart warning. | release with the bridge still unconfigured in `values-vm.yaml` | Playwright: LAN disabled without a bridge; port forwards rejected; mode switch restarts |
| 3 — Bridge + drill | Optional installer pack member + day-2 runbook; drill on a **second-NIC** node (option A), then **VLAN** (option B). | docs + optional pack member | §11 acceptance on A and B |
| 4 — Flat-LAN variant | Option C runbook with the console acknowledgement, MAC pinning, widened `try` window. | docs only until drilled | §11 on a node with console access |
| 5 — Hardening/perf | Host-firewall guidance, VLAN-per-guest option, vhost (5.2) only if measured. | follow-up release | security review sign-off |

Do not merge phases 1–2 into a release that also flips a node's machine config.
The release note must say machine-config-free.

---

## 11. Acceptance criteria

A phase is done when **all** of these are recorded with evidence (command output,
not prose) on a real node. Target guest for the stated goal: a **Windows 11 VM**
that boots on the LAN and receives a DHCP lease from the LAN router. That guest
is currently blocked by FR-VMT-13 (TPM 2.0, `[OPEN]` — a Windows 11 install
refuses to proceed without it), so the lease test below runs first on a Linux
cloud image and is repeated on Windows 11 when TPM lands. The lease mechanism is
identical (same bridge, same stable MAC, same router); what differs is only
whether the guest OS will install.

1. **Node stays reachable.** Before/after the bridge change, from another LAN
   host: `talosctl -n <node-ip> get links` and
   `curl -sk https://<naslos-url>/api/health` succeed; the node's address did not
   change (option C: same lease; options A/B: trivially, since the management
   interface is untouched).
2. **The bridge exists and is forwarding.** `talosctl get links` shows
   `br0 … bridge … up`; the member shows no address of its own (option C) or the
   VLAN member is present (option B).
3. **The tap is on the bridge.** With the VM running:
   `bridge link show` (from a privileged pod) lists the VM's `nt-<12 hex>` tap
   (or `tap*` when QEMU chose the name) on `br0`, and the guest MAC appears in
   `bridge fdb show dev br0`.
4. **The guest gets a DHCP lease from the LAN router.** The router's lease table
   shows the VM's name-derived MAC with an address in the LAN scope; inside the
   guest, `ip addr` / `ipconfig` shows that address, the LAN gateway and a
   working DNS server; the guest can `ping` another LAN host and reach the
   Internet.
5. **The guest is reachable from the LAN.** Another LAN host can reach a service
   the guest runs, with no Naslos port forward in the path.
6. **The NAS UI is still reachable from the LAN** and from the guest (Authelia
   login works from the guest — it is a normal LAN client).
7. **NAT is unaffected.** An existing NAT VM with a port forward still starts and
   forwards on the same release.
8. **Revert works.** The documented revert (or the `try` timeout, when exercised
   deliberately) restores the previous topology and the node's reachability.
9. **Failure is legible.** Point `virt.lanBridges` at a bridge that does not
   exist, and at a name not in `bridge.conf`: the API returns a clear `409`, the
   UI shows the reason, no QEMU process is started, and vmd logs the rejection.

**Windows 11 specifics.** A Windows 11 guest on the LAN needs Secure Boot
(FR-VMT-12, implemented) **and** TPM 2.0 (FR-VMT-13, `[OPEN]`: the vmd image has
no `swtpm`, so the record schema has no TPM flag — see [`vm-parity.md`](vm-parity.md)).
Until that lands, a Windows 11 install stops at its own hardware check, before it
ever reaches DHCP; that is a guest-OS gate, not a bridge gate, and the LAN work
in this document can therefore proceed and be proven with a Linux guest. The
Windows 11 half of the acceptance is recorded as **blocked on FR-VMT-13**, with
the concrete follow-up being: enable TPM, install Windows 11, confirm criteria
1–9 with the same hostname/MAC reservation. Do not mark FR-VMT-04's Windows case
done on a Linux-only drill.

---

## 12. Risks

| Risk | Likelihood | Impact | Mitigation |
| --- | --- | --- | --- |
| Node lockout from moving the management IP (option C) | medium | node unreachable, console trip | prefer A/B; `--mode=try --timeout 5m`; saved config; console + maintenance ISO as hard preconditions |
| New DHCP lease / address change when the bridge MAC differs | medium | UI/API lose the node, `certSANs` gap | pin `hardwareAddr` to the uplink MAC; preflight the MAC + reservation; confirm the same address inside the window |
| STP forwarding delay makes a good config look broken | high (if STP on) | false rollback, repeated attempts | `stp.enabled: false` for one-member bridges; widened timeout |
| `/dev/net/tun` absent in the pod | low (privileged + `/dev` mount) | LAN VMs fail to start | Phase-0 probe; `emptyDir` over `/dev/net` + `mknod` fallback |
| `qemu-bridge-helper` absent/misconfigured in the image | low | LAN VMs fail closed with EPERM | Phase-1 image test; allow-list is deny-by-default by design |
| A bridged guest attacks the management plane at L2 (option C) | medium | spoofing/flood/DoS on the node's own segment | VLAN bridge (B) or second NIC (A); host firewall; documented residual risk |
| Guest reaches agent/vmd/Talos/kube APIs as a LAN peer | certain | wider exposure of hostNetwork listeners | bearer token + TLS already; host firewall recommendation; document that LAN clients could already do this |
| Duplicate stable MACs across nodes on a shared L2 | low (single node) | DHCP conflict | per-node bridge/VLAN; reservation per VM; named in the runbook |
| Throughput regression (no vhost on the helper backend) | medium | slower guest networking | measure in the drill; 5.2 is the escalation path |
| Operator expects "expose VM web UI via Naslos" | high | support burden, wrong mental model | UI warning + docs: LAN VMs get no route/cert/Authelia |
| A routine upgrade re-renders the machine config and drops the bridge | low | guests lose the LAN | the bridge lives in `bootstrap/`/pack member, which `make install-vm` does not re-apply; the runbook records it |
| `--reuse-values` upgrade misses a new `virt.lanBridges` key | medium | allow-list empty, LAN refused | documented path never uses `--reuse-values` (`AGENTS.md`); refusal is fail-closed, not a silent NAT fallback |

---

## 13. Open questions

1. **Does the API's Talos client survive an address change?** `naslos-talosconfig`
   carries endpoints; a new lease means a stale endpoint. Does the API re-read
   endpoints, and does `certSANs` cover the new address? Needs a code read, not a
   guess.
2. **Is `-netdev bridge` really vhost-less in the pinned QEMU?** §5.1 assumes it;
   confirm in the drill before promising throughput.
3. **Does Talos v1.14.7 create `/dev/net/tun` on this hardware?** `talosctl ls /dev/net`
   on the node (read-only) answers it. **Resolved in implementation:** only when
   bridges are configured, the chart mounts a pod-local `emptyDir` at `/dev/net`
   (shadowing any host `/dev/net/tun`) and the capabilities probe creates the
   node with `mknod c 10 200` inside that private mount (the host `/dev` is
   never written); failure reports `lanReady: false` with a logged reason (fail
   closed). With `virt.lanBridges: []` the mount, probe and `mknod` are all
   skipped.
4. **Should the pack member carry VLAN support in v1,** or is option B a
   "docs + manual patch" first release? A `VLANConfig` + bridge member is more
   surface than a single `links: [eth0]`.
5. **Should `net.nic` name the bridge or the member NIC?** DM-7 says `nic`, and
   the removed macvtap draft used the physical NIC. **Resolved:** `net.nic`
   names the **bridge** (the thing the tap attaches to), with the members
   reported in capabilities; the spec DM-7 note states this.
6. **Does LAN mode need a way to read the guest's lease?** Today Naslos cannot
   see it. Reading the router's leases is out of scope; a guest reporting its own
   address through the guest agent is not something vmd has. **Resolved
   (confirmed):** "show the MAC, let the operator reserve" is the v1 answer —
   the stable MAC is shown in the wizard, list and detail.
7. **Host firewall: part of LAN mode's release or a separate hardening release?**
   §9 argues it should be recommended, not coupled.
8. **What happens to an existing NAT VM switched to LAN and back?** Forwards are
   dropped on the way to LAN; switching back starts with no forwards. Confirm the
   edit UI makes that explicit (it should) and that the record round-trips.

---

## 14. Proposed spec text (proposal only — `docs/spec.md` is not edited here)

If accepted, FR-VMT-04 is replaced and five sub-requirements (04a–04e) are added. The
wording keeps the existing prohibitions (no macvtap revival, no unvalidated
argv) and removes the assumption that the node's address must move.

> **FR-VMT-04** — VM networking has two modes. `nat` (the default) is QEMU slirp
> with per-VM editable TCP port forwards exposed on the node. `lan` attaches the
> guest's NIC to a **pre-existing** host bridge and is the only mode in which a
> guest obtains its own address on the physical network; it MUST be opt-in per VM
> and MUST require a bridge that the node operator has configured outside Naslos
> (a Talos `BridgeConfig` document; Naslos and the supervisor MUST NOT create,
> modify or delete host links). In `lan` mode the record MUST carry `net.nic`
> naming a bridge on the supervisor's configured allow-list, port forwards MUST
> be rejected (`422`), and the supervisor MUST refuse a bridge that is not in the
> allow-list or does not exist as a bridge link (`409`). In `nat` mode the record
> MUST NOT carry `net.nic`: a request that does is rejected (`422`), and a switch
> back to `nat` clears the stored value, so an optional field can never be inert
> in one mode and meaningful in the other. The guest's stable
> name-derived MAC MUST be preserved in both modes. A `lan` VM is a peer of the
> physical network: the UI MUST warn that it is outside Traefik/Authelia, that it
> can reach other LAN hosts, and that any hostNetwork listener on the node is
> reachable from it. The default install path MUST NOT create a bridge and MUST
> remain `nat`-only; enabling a bridge is a node-level network change with its
> own release note, runbook (console access, `--mode=try` with a widened
> timeout, saved config, maintenance ISO) and drill. A future implementer MUST
> NOT revive the removed macvtap path unchanged: its capability probe created a
> throwaway macvtap linked to `lo` (a false negative on kernels that do have
> macvtap), and the device was created without the guest's stable MAC, so
> macvtap's ingress filter dropped unicast to the guest. *(design:
> [`docs/vm-lan-bridge.md`](vm-lan-bridge.md))*
>
> **FR-VMT-04a** — `GET /api/virt/capabilities` MUST report the usable LAN
> bridges (`bridges: [{name, members, mtu, up}]`) and whether LAN mode is
> available (`lanReady`). A node with no configured bridge MUST report
> `lanReady: false`; the UI MUST disable LAN mode with the reason instead of
> failing at save time, and the API MUST NOT accept `mode: "lan"` on such a node.
>
> **FR-VMT-04b** — The supervisor MUST attach a `lan` guest through a
> deny-by-default mechanism whose allowed bridge set is fixed at configure time
> (not taken from the API request): QEMU's bridge backend with
> `qemu-bridge-helper` and a root-owned `bridge.conf` naming only the configured
> bridges, or an equivalent that creates the tap itself and passes it to QEMU by
> fd. The guest's stable MAC MUST be presented by the QEMU device; a host-side
> tap MAC MUST NOT be used as the guest's identity. A tap name the supervisor
> chooses MUST be at most 15 characters, derived from the VM name by a bounded
> function (not by concatenating it), and MUST be unique across VMs. The bridge
> name MUST be validated (length, character set, no path separators) and MUST
> match the allow-list before it reaches any process argument. The pod MUST
> remain `privileged` in the privileged workload namespace; LAN mode MUST NOT add
> host PID/IPC, a service-account token or any port/Service on the LAN.
>
> **FR-VMT-04c** — When the bridge is the node's management uplink, the change
> MUST be delivered as a machine-config patch that (a) removes the legacy
> `machine.network.interfaces` entry for that link in the same patch, (b) pins
> the bridge hardware address to the uplink's MAC so the DHCP lease and node
> address are preserved, (c) runs with `--mode=try` and a timeout no shorter than
> the verified bring-up time, (d) is applied only with console access available
> and a saved previous config plus a maintenance ISO, and (e) is confirmed with a
> genuinely different configuration update, never a reboot. `KubeNodeConfig.nodeIP.validSubnets`
> MUST cover the address the kubelet picks, per FR-NET-06.
>
> **FR-VMT-04d** — The installer pack MAY carry an optional machine-config
> member that creates a VM bridge (a bridge with no address on a dedicated
> second NIC or a VLAN sub-interface, or the primary uplink with FR-VMT-04c's
> safeguards). The default pack MUST NOT include or apply it, the default
> `machine-config/naslos-installer.yaml.tmpl` and its three placeholders MUST
> remain unchanged, and applying it MUST require an explicit operator opt-in
> recorded in the pack/installer contract. A routine Helm upgrade or web upgrade
> MUST never re-render link documents.
>
> **FR-VMT-04e** — Documentation: the bridge design, the option matrix (second
> NIC / VLAN / primary uplink), the rollout and revert runbook, and the isolation
> consequences MUST be documented and kept current
> (`docs/vm-lan-bridge.md`, `docs/vm-parity.md`, `docs/virtual-machines.md`,
> `docs/deployment.md`). The acceptance drill (guest receives a DHCP lease from
> the LAN router, node and UI stay reachable, NAT unaffected, revert works) MUST
> be recorded with evidence before the requirement leaves `[OPEN]`.

Two corollaries for the existing text, if this is accepted: FR-VMT-02's "the
NAT-only network mode" becomes "the network mode and, for `lan`, the bridge
allow-list"; DM-7 needs no change (it already has `mode`/`nic`), but `nic`'s
meaning as a **bridge** name should be stated next to the schema.

---

## 15. Sources

Sidero Labs, Talos v1.14:

- BridgeConfig reference — <https://docs.siderolabs.com/talos/v1.14/reference/configuration/network/bridgeconfig>
- Bridge (concept and example) — <https://docs.siderolabs.com/talos/v1.14/networking/logical/bridge>
- VLANConfig reference (VLAN link as a bridge member) — <https://docs.siderolabs.com/talos/v1.14/reference/configuration/network/vlanconfig>
- Dynamic addressing (DHCPv4Config, client identifier, explicit-config disables
  default DHCP) — <https://docs.siderolabs.com/talos/v1.14/networking/configuration/dynamic>
- Edit Machine Configuration (`--mode=try`, revert window, no `--mode=reboot` in
  1.14) — <https://docs.siderolabs.com/talos/v1.14/configure-your-talos-cluster/system-configuration/editing-machine-configuration>
- talosctl reference (`--timeout` default `1m0s` for `try`) — <https://docs.siderolabs.com/talos/v1.14/reference/cli>
- Networking resources (try mode rationale, `talosctl get links/addresses/routes`) — <https://docs.siderolabs.com/talos/v1.14/learn-more/networking-resources>
- KubeNodeConfig (`nodeIP.validSubnets`) — <https://docs.siderolabs.com/talos/v1.14/reference/configuration/kubernetes/kubenodeconfig>
- Multihoming (kubelet nodeIP and subnets) — <https://docs.siderolabs.com/talos/v1.14/networking/multihoming>
- Install KubeVirt on Talos (bridge mode is the sanctioned pattern; `LinkStatus`
  output) — <https://docs.siderolabs.com/talos/v1.14/advanced-guides/install-kubevirt>
- Multi-document network configuration epic — <https://github.com/siderolabs/talos/issues/10925>
- Bridges + VLANs worked example — <https://github.com/siderolabs/talos/discussions/11713>
- What's New in Talos 1.8 (`/dev/net/tun` and runc) — <https://docs.siderolabs.com/talos/v1.8/getting-started/what%27s-new-in-talos>
- Device plugins (`/dev/net/tun` exposure) — <https://docs.siderolabs.com/kubernetes-guides/advanced-guides/device-plugins>

QEMU / host side:

- `qemu-system(1)`, Debian bookworm (`-netdev bridge`, `-netdev tap`, helper
  default path) — <https://manpages.debian.org/bookworm/qemu-system-common/qemu-system.1>
- Guix cookbook, network bridge for QEMU (root-only `bridge.conf`, deny by
  default) — <https://guix.gnu.org/cookbook/en/html_node/Network-bridge-for-QEMU.html>
- Mike42, "How to use the qemu-bridge-helper on Debian 10" (`qemu-system-common`,
  `allow <br>`, setuid is for unprivileged QEMU) — <https://mike42.me/blog/2019-08-how-to-use-the-qemu-bridge-helper-on-debian-10>
- OpenWrt `qemustart` notes (helper ACL semantics) — <https://git-03.infra.openwrt.org/openwrt/openwrt/plain/scripts/qemustart>
- Kernel TUN/TAP driver (`/dev/net/tun`, `mknod c 10 200`) — <https://docs.kernel.org/networking/tuntap.html>

In-repo evidence:

- `docs/spec.md` FR-VMT-04 (~2241), FR-VMT-02, FR-VMT-12/13, FR-NET-01…06, DM-7
- `docs/vm-parity.md#lan-bridge-fr-vmt-04`, `docs/virtual-machines.md#networking`
- `rust/vmd/src/args.rs:55-58` (stable MAC), `:171-180` (slirp netdev),
  `rust/vmd/src/model.rs:32-38` (`NetMode`), `:90-97` (`NetSpec`),
  `rust/vmd/src/capabilities.rs:54-74` (physical NIC inventory)
- `charts/naslos/templates/virt-deployment.yaml` (privileged, hostNetwork, mounts)
- `charts/naslos/templates/namespace.yaml:30-44` (PSA privileged)
- `charts/naslos/values.yaml:1102-1112` (host firewall), `:1165-1200` (`virt`)
- `bootstrap/vm/naslos-vm.yaml:25-28`, `bootstrap/installer/naslos-installer.yaml.tmpl:42-45`
- `docs/installer-contract.md` §1.1, `docs/deployment.md#day-2-network-changes-fr-net`,
  `docs/operations.md#network-recovery`
