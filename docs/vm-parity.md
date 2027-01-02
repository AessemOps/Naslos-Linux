# VM parity: remaining gaps (`FR-VMT`)

This page tracks the VM capabilities that are designed but **not implemented**.
Secure Boot (FR-VMT-12), TPM 2.0 (FR-VMT-13), disk import/export (FR-VMT-14),
the LAN bridge (FR-VMT-04) and the rest of the shipped VM feature set are
covered in [virtual-machines.md](virtual-machines.md); the normative
requirements are in [spec.md](spec.md) §3.13. Nothing on this page is wired
into the chart, the API, the UI or the supervisor today: each item lists the
requirement shape, the blocking dependencies and the review needed before
implementation.

| Gap | Spec | Status | Why it is separate |
| --- | --- | --- | --- |
| PCIe/USB/GPU passthrough | FR-VMT-15 | `[OPEN]` | Talos device plugins, new privileged host devices, mandatory security review |

**Shipped since this page was written:**
- **LAN bridge (FR-VMT-04a–d)** — implemented in 0.10.0, **live drill owed**
  (FR-VMT-04e stays `[OPEN]` in [spec.md](spec.md)): `net.mode: "lan"` plus
  `net.nic` naming a pre-existing Talos `BridgeConfig` host bridge, the
  `virt.lanBridges` allow-list, deny-by-default `/etc/qemu/bridge.conf`,
  `qemu-bridge-helper` attach with the stable name-derived MAC on the QEMU
  device, `bridges`/`lanReady` capabilities, the API `409`/`503` fail-closed
  gates, the wizard/list/detail UI (bridge picker, MAC, explicit isolation
  warning, mode-switch restart warning), and the optional installer pack
  member `machine-config/vm-lan-bridge.yaml` (served only on explicit
  operator opt-in). See [virtual-machines.md](virtual-machines.md) and the
  design/runbook [vm-lan-bridge.md](vm-lan-bridge.md).
- **TPM 2.0 (FR-VMT-13)** — `swtpm` in the vmd image, a supervised per-VM
  emulator with state under `<dataset>/tpm/`, the QEMU `tpm-crb` device,
  `tpm` in DM-7 and a capability flag.
- **disk import/export (FR-VMT-14)** — `qemu-img info` probing with a fixed
  format allow-list and backing-file refusal, dataset-confined staging and
  atomic rename for import, and a stopped-only streamed export.

## LAN bridge (FR-VMT-04) — implemented, live drill owed

The design/adoption status is now shipped code (0.10.0): NAT remains the
default and the only mode on a default install; LAN attachment is opt-in per
VM against a bridge the operator configured outside Naslos (a Talos
`BridgeConfig` with no address on a dedicated second NIC or a VLAN
sub-interface; the primary-uplink variant stays a day-2 runbook with
console/`try`/MAC-pinning safeguards). The acceptance drill in
[vm-lan-bridge.md §11](vm-lan-bridge.md#11-acceptance-criteria) — a Linux guest
gets a DHCP lease from the LAN router, node/UI stay reachable, NAT is
unaffected, revert works; then Windows 11 once TPM is in the guest image — is
**owed** before FR-VMT-04e leaves `[OPEN]`. Full design (topologies, tap
attach, safe rollout, installer/UI surface, isolation): **[vm-lan-bridge.md](vm-lan-bridge.md)**.

**Do not revive macvtap.** The removed draft's probe created a throwaway
macvtap linked to `lo` (a false negative on kernels that support macvtap), and
the device was created without the guest's stable MAC, so macvtap's ingress
filter dropped unicast traffic to the guest.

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
