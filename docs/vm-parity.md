# VM parity: remaining gaps (`FR-VMT`)

This page tracks the VM capabilities that are designed but **not implemented**.
Secure Boot (FR-VMT-12), TPM 2.0 (FR-VMT-13), disk import/export (FR-VMT-14)
and the rest of the shipped VM feature set are covered in
[virtual-machines.md](virtual-machines.md); the normative requirements are in
[spec.md](spec.md) §3.13. Nothing on this page is wired into the chart, the API,
the UI or the supervisor today: each item lists the requirement shape, the
blocking dependencies and the review needed before implementation.

| Gap | Spec | Status | Why it is separate |
| --- | --- | --- | --- |
| LAN bridge | FR-VMT-04 | `[OPEN]` | Re-addresses the node's primary interface in the Talos machine config; own release |
| PCIe/USB/GPU passthrough | FR-VMT-15 | `[OPEN]` | Talos device plugins, new privileged host devices, mandatory security review |

**Shipped since this page was written:** TPM 2.0 (FR-VMT-13) — `swtpm` in the
vmd image, a supervised per-VM emulator with state under `<dataset>/tpm/`, the
QEMU `tpm-crb` device, `tpm` in DM-7 and a capability flag — and disk
import/export (FR-VMT-14) — `qemu-img info` probing with a fixed format
allow-list and backing-file refusal, dataset-confined staging and atomic
rename for import, and a stopped-only streamed export. See
[virtual-machines.md](virtual-machines.md).

## LAN bridge (FR-VMT-04)

Today the only networking mode is NAT (QEMU slirp) with TCP port forwards.
A guest that needs its own DHCP address on the LAN requires a host bridge.
Full design (topologies, tap attach, safe rollout, installer/UI surface,
isolation, proposed spec text): **[vm-lan-bridge.md](vm-lan-bridge.md)**.

**Requirement shape**

- `net.mode: "lan"` plus `net.nic` naming one of the physical NICs reported by
  `GET /api/virt/capabilities`; port forwards are rejected in LAN mode. The
  record fields already exist for forward compatibility.
- The bridge is created by a Talos `BridgeConfig` machine-config document (the
  sanctioned KubeVirt-on-Talos pattern), not by vmd. A separate release must
  add it to the declarative install path and to `KubeNodeConfig.nodeIP.validSubnets`
  when the primary address moves.
- vmd attaches the QEMU tap to that bridge and keeps the VM's stable
  name-derived MAC; MTU and IPv6 follow the bridge.
- The change must preserve API/UI reachability through the bridge, and needs a
  documented revert path (the day-2 network try/revert pattern in
  `docs/deployment.md` is the precedent).

**Do not revive macvtap.** The removed draft's probe created a throwaway
macvtap linked to `lo` (a false negative on kernels that support macvtap), and
the device was created without the guest's stable MAC, so macvtap's ingress
filter dropped unicast traffic to the guest.

**Release constraint:** the node's primary interface is re-addressed, so this
cannot ship as a quiet VM patch; it needs its own release, an upgrade note and
a live drill on a node with a second physical NIC.

## PCIe / USB / GPU passthrough (FR-VMT-15)

No host device can be attached to a VM today. This is the largest VM gap and
the one with the highest security cost.

**Requirement shape**

- A Talos device-plugin/extension path for `vfio-pci` (IOMMU on, device bound
  to `vfio-pci`, ACS/IOMMU-group reporting) plus a capability report that lists
  only passthrough-safe devices. USB passthrough (`usb-host`) needs an
  explicit host device allow-list from `/dev/bus/usb`.
- A per-VM device record (vendor/device or PCI address, never an arbitrary
  host path) rendered by vmd as `-device vfio-pci,host=…` or
  `-device usb-host,…`; devices are exclusive, reset on VM stop, and refused
  when already claimed.
- The supervisor pod is already privileged, but passthrough adds new host
  device nodes and a DMA-capable path into the guest. **Security review is
  mandatory** before any code: DMA/IOMMU escape risk, malicious device
  firmware, host-driver detach/reset, secrets in guest memory, snapshot and
  rollback semantics (device state cannot be snapshotted), and audit of every
  attach/detach.
- Chart/install changes (device plugin, node labels, privileged mounts) and a
  live drill on hardware with a spare GPU/USB controller are prerequisites;
  feature detection must degrade to "unavailable", never to a broken start.
- This cannot be implemented in the API/UI alone: vmd and the Talos node
  configuration change together.

## Out of scope here

- Secure Boot custom key enrollment (the shipped path uses the Microsoft keys
  pre-enrolled by the distro vars template).
- VM HA/failover, live migration and vGPU partitioning.
- A second hypervisor (KubeVirt/libvirt/Incus) or a host shell.
