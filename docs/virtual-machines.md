# Virtual machines (FR-VMT)

Naslos 0.4 ships a first-party QEMU/KVM hypervisor: the node itself runs VMs
with a browser console, ZFS-backed disks and cloud-init provisioning, the
same "the API is the brain" architecture the shares use. There is no
libvirt and no KubeVirt; a ~3k-line privileged supervisor (`naslos-vmd`)
owns the QEMU processes and nothing else.

```
browser ── noVNC (RFB over WS) ──> naslos-api ── WS tunnel (vmd TLS + token) ──> naslos-vmd ── 127.0.0.1 TCP ──> QEMU VNC
browser ── /api/virt/* ──> naslos-api ── token+TLS ──> naslos-vmd (QMP) ──> QEMU
naslos-api ── zfs create/destroy/rollback ──> naslos-agent ──> ZFS datasets
```

## Architecture

| Piece | Role |
| --- | --- |
| `naslos-vmd` (`rust/vmd`, image `ghcr.io/aessemops/naslos-vmd`) | Privileged hostNetwork pod, one per node (`Recreate`). Validates, builds every QEMU argument from the validated model (golden-tested), supervises children, speaks QMP (graceful stop, VNC passwords, balloon stats), generates cloud-init seeds, and serves the image library at `<pool>/vms/isos`. |
| `naslos-api` (`rust/api/src/virt.rs`, `server/virt.rs`) | The brain: validates every record, persists `vms.json` on the state PVC, renders the whole desired config and pushes it (`PUT /api/v1/vms/config` on vmd, revision-tagged: an identical
  revision is a no-op). State is always derived live from vmd and never
  persisted. |
| `naslos-agent` | Still the only ZFS writer: VM datasets are created/destroyed/snapshotted/rolled-back through the existing dataset APIs. |
| QEMU (`qemu-system-x86_64`, Debian package) | The hypervisor, unmodified distro binaries; q35 machine, virtio defaults, OVMF (UEFI) firmware by default with a per-VM writable vars copy, optional OVMF Secure Boot (`secureBoot`), optional `swtpm` TPM 2.0 (`tpm`), SeaBIOS selectable for legacy guests, and `qemu-bridge-helper` (from `qemu-system-common`) for LAN mode. |

Why not KubeVirt: the node runs Kubernetes 1.37, ahead of KubeVirt's
supported skew, and KubeVirt demands bare-metal K8s features that add
operational surface a single-node appliance does not need. Why not
libvirt/Incus: a second privileged daemon whose config surface we would
have to mirror, audit and troubleshoot, versus a small supervisor whose
entire command line is pinned by unit tests.

## Storage

- A VM's dataset is `<pool>/vms/<name>`, created by the API through the
  agent with `quota` equal to the declared disk size and
  `compression=off` (the image is already compressed/sparse).
- The disk image is `<dataset>/disk.qcow2` (or `disk.qcow2` in raw mode —
  the file name stays, the format flag changes), created **sparse** on first
  start, or seeded from a library cloud image (`disk.sourceImage`) with
  `qemu-img convert` + resize to the declared size.
- `disk.format`, `disk.bus`, `disk.sourceImage` and `pool` are **immutable
  after creation**; the API answers `409` if an edit tries to change them.
  A `disk.sizeGB` change is also refused (`409`): growing a disk needs
  `qemu-img resize` plus a matching `zfs set quota`, and the supervisor API
  does not expose that yet — recreate the VM at the new size instead. The
  residual is tracked with R-047. The image *content* can still be replaced
  out of band with the disk import action (FR-VMT-14) while the VM is
  stopped.
- UEFI vars are a per-VM copy (`<dataset>/vars.fd`) made on first start;
  Secure Boot uses a separate copy (`<dataset>/vars.secboot.fd`) so the two
  NVRAM stores never mix. The seed ISO is `<dataset>/seed.iso`, regenerated
  on every start.
- QEMU's stderr lands in `<dataset>/qemu.log` — the first place to look
  when a VM refuses to start. A TPM-enabled VM also writes
  `<dataset>/swtpm.log` and keeps its emulated TPM state in `<dataset>/tpm/`.
- The image library is `<pool>/vms/isos` (flat file names). It is created
  lazily with the first VM or the first library upload/import.
- Snapshots are ordinary ZFS snapshots of the dataset (created through the
  agent, so Buddy backs them up like any other dataset). While a VM runs a
  snapshot is **crash-consistent** — the equivalent of yanking the power
  cord; prefer stopping the VM for a clean backup point.
- Restore is `zfs rollback -r` and rolls the dataset back to the target:
  **every snapshot newer than it is destroyed, and the guest loses all state
  written after that point** (the reset is irreversible). The call requires
  `?confirm=<name>`; a missing or mismatched name is `400`. It fails closed —
  `503` when vmd is absent, `502` when the live report is unreadable, `409`
  unless the VM is positively reported `stopped`. Deleting a VM carries the
  same `confirm=<name>` requirement and the same fail-closed checks, and both
  serialize with start/stop through a per-VM lifecycle lock so a delete can
  never interleave with a queued start.

## Firmware and Secure Boot

- **UEFI (OVMF) is the default**; BIOS (SeaBIOS) stays selectable for legacy
  guests. UEFI keeps a per-VM writable NVRAM store (`vars.fd`).
- **Secure Boot is opt-in per VM** (`secureBoot`, default `false`, UEFI
  only). When enabled, vmd boots the SMM-enabled OVMF Secure Boot code image
  (`OVMF_CODE_4M.secboot.fd` on Debian), a per-VM `vars.secboot.fd`
  initialized from the key-enrolled `OVMF_VARS_4M.ms.fd`, `smm=on`, the
  secure pflash global and the ICH9 S3-disable global from the edk2 reference
  command line. The guest therefore boots only signed boot loaders that chain
  to the Microsoft keys already in that vars template (Windows, or a Linux
  distro's signed shim). Custom key enrollment is not exposed in the UI or
  API.
- The supervisor reports whether its image has the Secure Boot pair as
  `secureBoot` on `GET /api/virt/capabilities`. The UI disables the checkbox
  when false, and a start request that asks for Secure Boot on an image
  without the pair fails with an actionable error instead of silently booting
  the plain UEFI firmware. Toggling the flag on a running VM recreates the
  QEMU process.
- Operators can override the detected paths with
  `VMD_UEFI_CODE`/`VMD_UEFI_VARS` (plain UEFI) and
  `VMD_UEFI_SECBOOT_CODE`/`VMD_UEFI_SECBOOT_VARS` (Secure Boot); both
  variables of a pair must be set.
- **TPM 2.0 is opt-in per VM** (`tpm`, default `false`, UEFI only). The vmd
  image ships `swtpm`/`swtpm-tools`; for a TPM-enabled VM the supervisor
  starts one `swtpm socket --tpm2 --tpmstate dir=<dataset>/tpm --ctrl
  type=unixio,path=<run-dir>/<name>.swtpm-sock` process **before** QEMU and
  stops it with the VM (`kill_on_drop`, so a cancelled start or pod restart
  cannot orphan it). QEMU drives it over a unix chardev as
  `-tpmdev emulator,id=tpm0,chardev=chrtpm -device tpm-crb,tpmdev=tpm0`.
  The TPM state lives in `<dataset>/tpm/`, so ZFS snapshots capture it and
  deleting the VM dataset deletes it; it is never copied into the ISO library.
  `GET /api/virt/capabilities` reports `tpm` (true when `swtpm` is on PATH);
  a start that asks for a TPM on an image without `swtpm` fails with an
  actionable error instead of booting a device-less guest, and the UI disables
  the checkbox when the capability is false. **Windows 11 needs UEFI + Secure
  Boot + TPM 2.0** — enable all three. swtpm runs as the same in-pod user as
  vmd, needs no new host mount, and its control socket is confined to the
  per-VM path under `/run/vmd`.

## Networking

- **NAT (default)**: QEMU slirp. The VM reaches the LAN/Internet through
  the node; inbound access is via editable TCP port forwards
  (`node:port → guest:port`) in the create/edit wizard. The ports listen
  on the node itself — same reachability as an SMB share.
- **LAN mode (FR-VMT-04, opt-in per VM)**: the guest's NIC attaches to a
  **pre-existing host bridge** and obtains its own DHCP address on the
  physical network. The bridge is a Talos machine-config artefact
  (`BridgeConfig`, never created or modified by Naslos or vmd); the operator
  declares which bridges vmd may use with `virt.lanBridges` (a list of
  bridge-name strings; the chart default is empty, which refuses LAN mode
  and disables it in the UI). `lanReady` in `GET /api/virt/capabilities`
  is true only when a configured bridge exists as a bridge link, is allowed
  by the pod's deny-by-default `/etc/qemu/bridge.conf`, `qemu-bridge-helper`
  is executable and `/dev/net/tun` is usable; the chart renders `bridge.conf`
  (`allow <name>` per entry) only when `virt.lanBridges` is non-empty, passes
  `VMD_LAN_BRIDGES` to vmd and mounts a pod-local `emptyDir` at `/dev/net`
  (the emptyDir hides any host `/dev/net/tun`, so vmd creates the tun node
  there with `mknod` and LAN readiness depends on that succeeding; host `/dev`
  is never written. With the default empty list `/dev/net` is not probed or
  mounted). The supervisor starts QEMU with
  `-netdev bridge,id=net0,br=<bridge>,helper=/usr/lib/qemu/qemu-bridge-helper`
  plus the existing `virtio-net-pci,netdev=net0,mac=<stable MAC>` device; the
  stable name-derived MAC lives on the device (never on a tap) and is shown
  in the wizard/list/detail so the operator can add a DHCP reservation.
- **Mode rules**: `net.nic` names the **bridge** (not its member NIC).
  `lan` requires `nic` and rejects port forwards (`422`); `nat` forbids
  `nic` (`422`), and switching a VM back to `nat` clears the stored value.
  The API refuses `mode: "lan"` when `lanReady` is false (`409` naming the
  configured bridges) or when capabilities are unreachable (`503`, fail
  closed); vmd re-checks the allow-list and bridge link at config push and
  start time and fails closed (no silent NAT fallback). Changing the mode on
  a running VM recreates the QEMU process (the VM restarts). See
  [vm-lan-bridge.md](vm-lan-bridge.md) for the full design, the option matrix
  (second NIC / VLAN / primary uplink), and the rollout/revert runbook.
- **Isolation warning**: a LAN VM is a peer on your physical network. It is
  outside Traefik and Authelia (no route, domain or certificate), it can
  reach other LAN hosts, and any hostNetwork listener on the node (agent
  `:9090`, vmd `:9091`, Talos `:50000`, kube `:6443`/`:10250`) is reachable
  from it as a normal LAN peer. The UI shows this warning in the wizard.
  Prefer a dedicated second NIC or a VLAN bridge over the primary uplink
  (option C, day-2 runbook only); consider enabling the optional Cilium host
  firewall and keep the firewall guidance in
  [vm-lan-bridge.md §9](vm-lan-bridge.md#9-firewall-and-isolation).
- The earlier macvtap draft was removed rather than shipped: its probe could
  false-negative on kernels that do have macvtap, and the device was created
  without the guest's stable MAC, so its ingress filter would have dropped
  unicast traffic to the guest. Do not revive it.

## Provisioning (cloud-init)

When enabled, vmd generates a NoCloud seed ISO (`cidata`, genisoimage)
from the form fields only: hostname, user, SSH public keys. Passwords are
never accepted: `ssh_pwauth: false` and `lock_passwd: true` are baked in,
so the image cannot fall back to password login. The `instance-id` in the
seed changes with the seed content, so editing keys re-runs cloud-init on
the next boot.

To provision a cloud image (e.g. Ubuntu cloud): import the `.qcow2`/`.img`
into the library (URL import works well), create the VM with
**Seed the disk from a cloud image**, start it — the disk is seeded and
resized to the declared size, the seed carries your user/keys, and the VM
boots straight to SSH.

## Console

`GET /api/ws/vm/{name}/vnc` (owner-gated like every `/api` route):

- A plain GET is the **preflight**: `{vncPort, vncPassword, status}` or a
  readable error (`409` while the VM is stopped). A browser cannot read a
  failed websocket handshake, so this is how the page shows "start the VM
  first".
- A websocket upgrade bridges RFB bytes to QEMU's VNC listener on the
  node — the websockify pattern implemented inside the API (no extra
  process). The bridge enforces a strict origin policy (the browser
  `Origin` must be exactly the HTTPS authority of the request's own `Host`,
  port included; HTTP and SSO/base-domain expansion are refused), a per-VM
  attach rate limit, max-session/idle timeouts and a concurrent-session
  semaphore (`api.virtConsole` values: 4 h / 10 min / 4 sessions).
- QEMU's VNC listener binds **loopback only** (`127.0.0.1`), so it is never
  directly reachable from the LAN or the pod network. The API bridges through
  an authenticated tunnel on vmd's existing TLS listener: the API's
  `vnc_bridge` opens a WebSocket to `/api/v1/vms/{name}/vnc?port=<port>` on
  vmd with the bearer token, and vmd proxies the bytes to
  `127.0.0.1:<port>`. The route is behind the same token middleware as every
  other vmd API, refuses any port outside the configured VNC display range,
  and requires the path VM name to own that port (`5900 + display`). Both
  checks together mean a token cannot turn the tunnel into a proxy for
  another VM's console or an arbitrary loopback service.
- Each console session writes an audit begin/end record attributed to the
  owner; the route refuses to start (`503`) while the audit log is degraded,
  and a failed audit write during the session marks the log degraded.
- The client is noVNC (`@novnc/novnc` 1.5.0, MPL-2.0 — see CREDITS.md),
  which performs the standard VNC auth against QEMU using the per-boot
  password vmd set over QMP. QEMU's VNC listener is password-protected;
  the password rotates every boot and is only ever handed to the browser
  through the preflight above.
- 1.5.0 is pinned deliberately: noVNC ≥1.6 uses a top-level `await`
  (WebCodecs H.264 probe) that the UI's build target does not support, and
  QEMU's VNC never streams H.264 anyway.

## Uploads and URL imports

- Browser upload: chunked (8 MiB `application/octet-stream` requests, XHR
  progress), relayed by the API **without buffering the file in API
  memory**, appended at an explicit offset by vmd. The route is the API's
  one of the two non-JSON bodies (the other is the FR-FILE upload chunk); the
  content-type carve-out is scoped to
  `/api/virt/images/upload` (contract-tested) and octet-stream still
  forces a CORS preflight, so the CSRF posture is unchanged.
  - vmd stages the upload in `<name>.part` (created with `create_new` and
    `O_NOFOLLOW`) and renames it into the library only on the `final=true`
    chunk. A failed or over-cap upload never replaces the previous image,
    and a planted symlink is refused rather than followed. A failed publish
    removes its staged file, and the next upload (or URL import) start
    sweeps any orphaned `.part` files left by a crash.
  - `offset` must equal the current staged size, so chunks are strictly
    contiguous. The browser generates one owner token per upload (mandatory
    `owner` query parameter on every chunk) and echoes it; a chunk from a
    different owner is refused (`409`) instead of discarding the active
    upload's progress. The token is stored in `sessionStorage` per pool+name,
    so a panel reload resumes the same server session; a fresh browser starts
    clean only once the old session is reclaimable (an idle session expires
    after two hours, and each chunk refreshes it). A stale offset, a lost
    staging file and an expired session all tell the caller to restart from
    offset 0: the same owner may then restart its own session, and only an
    idle session may be superseded by another owner. A retried chunk rewinds
    the staged file to the request's start offset. A chunk can never attach to
    a URL import's staging file.
  - `DELETE /api/virt/images/upload?pool=&name=&owner=` releases a session:
    only its owner may delete the staged `.part` (409 for another client or a
    URL import; an absent session is an idempotent `200`). The panel calls it
    from its "Cancel upload" action and after an owner-mismatch conflict.
  - The 32 GiB cap applies to the whole upload (`offset + bytes`), not to
    one request; an over-cap upload is removed and returns `413`.
  - Replacing an existing library image requires `confirm=<name>`; the
    Images panel detects that the upload/import target is already listed and
    shows an explicit "Replace the existing image" checkbox before it sends
    the confirmation. A `409` reloads the listing first, so a stale library
    view still reveals the checkbox instead of looping on the same refusal. vmd refuses the replacement (or a delete) while a
    running/starting VM attaches the file as its ISO or `disk.sourceImage`
    (`409`), including a re-check immediately before a URL import publishes.
  - The API route forwards the confirmation verbatim: a re-upload that
    would replace an existing image must send `confirm=<name>` on
    `/api/virt/images/upload`, and a refused overwrite reaches the caller
    as `409 Conflict` (not a bad-gateway) with the supervisor's reason.
- URL import: the node downloads the image itself (`202 Accepted`; errors
  surface in the library listing). vmd is hostNetwork, whose traffic is
  exempt from pod egress policy, so the FR-DNS-07 SSRF guard is the
  control: http(s) only, every resolved address must be public
  (loopback/private/link-local/CGNAT/NAT64/mapped-v6 all refused),
  redirects re-validated hop by hop and pinned to the vetted address, 3
  hops max, optional sha256 verified (mismatch deletes the staged file).
  Importing over an existing library name likewise requires an explicit
  `"confirm": "<name>"` field in the `POST /api/virt/images/import` body;
  without it the import refuses to replace the existing image and records
  the refusal in the library listing.
  The download is staged in `<name>.part` like an upload, and replacing an
  existing image needs `"confirm": "<name>"` in the request body.
- Deletion is `DELETE /api/virt/images/{name}` (there is no mutating GET
  alias); it refuses while a running VM attaches the image.

## Disk import and export (FR-VMT-14)

- **Import** (`POST /api/virt/vms/{name}/disk/import`, body
  `{source, confirm?}`): the source is a **library file** (`isos/<file>`)
  uploaded through the chunked-upload path above, so importing a disk is
  "upload it into the library, then import it into the VM". vmd probes the
  source with `qemu-img info --output=json` and refuses a **backing file**
  (an overlay would pull an external chain into the guest) or a format
  outside the allow-list (`qcow2`, `raw`, `vmdk`, `vdi`, `vhdx`). It refuses
  a source whose **virtual size** exceeds the VM's declared `disk.sizeGB`
  (== the dataset quota), converts to a staging file inside the VM dataset,
  and atomically renames it to `disk.qcow2` only on success, so a failed
  import never destroys the current disk. Replacing an existing disk needs
  `confirm=<name>`.
- The **output format is not caller-controlled**: it is the record's
  `disk.format`, and the source format is the detected one — never a string
  from the request.
- **Export** (`GET /api/virt/vms/{name}/disk/export?format=qcow2|raw`) is a
  streamed download, **refused while the VM is running** (fail closed like
  delete/restore: no live report means no export). vmd converts the disk to a
  staging file (`qcow2` or `raw` only) and streams it; the staging copy is
  deleted when the transfer ends or the connection drops. Orphaned staging
  files older than an hour are swept on the next export.
- Both run `qemu-img` argv-only (no shell) and keep every path inside the VM
  dataset / image library; a symlinked source, disk or dataset directory is
  refused. The API serializes an import with the VM's lifecycle actions so a
  start cannot interleave with the conversion, and its client deadline covers
  the full one-hour conversion (not the 3-minute JSON deadline).
- **Space:** the staging copy is written **inside the VM dataset** (a rename
  across ZFS datasets is `EXDEV`, so it must share the destination), whose
  quota equals `disk.sizeGB`. `statvfs` reports the dataset's *remaining*
  quota, so the preflight compares the converted copy's estimated size
  (`qemu-img info` `actual-size` for import, the current `disk.qcow2` size for
  export) against it directly — the existing disk is already excluded, not
  added again. Both refuse early with **507 Insufficient Storage** and a clear
  message rather than failing mid-conversion with `ENOSPC`. On import the
  converted file is `fsync`ed **before** the atomic rename, and the dataset
  directory is `fsync`ed **after** it (a directory sync only makes the rename
  durable once it has happened; a post-rename sync failure is logged, not
  fatal), so a crash cannot leave a truncated disk in place of the previous
  one.
- **Export download** is a plain browser navigation to the route (streamed to
  disk), never a buffered `Blob`: a multi-GiB disk would exhaust the tab.

## Autostart, failure events, stats

- On API startup the desired config is re-pushed; autostart-marked VMs are
  set `desired=running` (pod restart = VM restart for autostart VMs — flip
  autostart off before a maintenance restart if you want a VM to stay
  down). vmd waits bounded (60 s) for a fresh dataset mountpoint to appear
  before starting: the agent mounts the dataset via `chroot /host`, and its
  host-root bind is Bidirectional so the mount reaches the host and
  propagates into vmd's `/var/mnt` without a pod restart (a pre-Bidirectional
  agent left the mount pod-local and this wait was the 60s failure).
- Reconciles are serialized and generation-checked: two config pushes never
  run two reconcilers at once, a slow older push is a no-op, and a start
  reserves the VM name + VNC display under the state lock before the 60 s
  dataset wait. QEMU is spawned with `kill_on_drop(true)`, so a cancelled
  start or a supervisor shutdown cannot orphan a process.
- The watchdog reconciles every 30 s: a desired-running VM whose QEMU
  exited is restarted (and re-reported in the live view), and a reaped
  entry is treated as absent by start/stop instead of as alive.
- A VM that fails to start or exits unexpectedly raises an ntfy
  notification (`vm_failed` / `vm_exited_unexpected`) — enable them on the
  Notifications page. Transitions only: one message per failure.
- vCPU/RAM: CPU is the QEMU process average since start; guest memory
  comes from the virtio balloon (`query-balloon`), so it reads 0 until the
  guest's balloon driver is up.

## Security posture

- vmd is privileged by design (KVM, dataset writes). Its
  HTTP API is on the node's network, so it carries the exact agent
  posture: a chart-generated bearer token (`naslos-vmd` Secret) checked on
  every route but `/health`, and chart-generated TLS (PF-M5) —
  `naslos-vmd-tls` + a CA-only copy pinned by the API client. No plaintext
  opt-out exists short of an explicit `VMD_ALLOW_PLAINTEXT=1` for local
  development.
- The NetworkPolicy for vmd records intent (:9091 from the API only) but
  hostNetwork pods are exempt from pod-level policy — the token + TLS are
  the enforcement, exactly like the agent.
- SEC-1: no unvalidated string reaches a QEMU command line. Names are
  DNS-1123, library references are flat validated file names, and the
  argument builder is pinned by golden tests on both sides (the API
  validates, vmd re-validates, then renders). Secure Boot is a boolean enum
  choice, never a caller-supplied firmware path, and the render pins the
  secboot/SMM/secure-pflash options.
- Every vmd-created path under `<pool>/vms` (`disk.qcow2`, `vars*.fd`,
  `qemu.log`, `seed.iso`, library images and the `.part` staging files) is
  checked with `symlink_metadata`/`O_NOFOLLOW` and a pre-existing symlink is
  refused. A share-writable dataset directory therefore cannot redirect a
  QEMU open, a log truncate, or an image write to a host file.
- The cloud-init seed quotes every YAML scalar (single quotes, `''` escape)
  and rejects every control character (including `\r`, NEL and U+2028/2029)
  in an SSH key, so a key comment cannot inject another cloud-config
  directive.
- Secure Boot is guest firmware trust, not additional host isolation: vmd is
  still privileged, the Secure Boot pair comes from the same distro `ovmf`
  package already in the image, and no new host mount or device is added.
  TPM is a per-VM `swtpm` process emulating the device in userspace; it adds
  no host device and no new mount — its state stays in `<dataset>/tpm/`.
- The QEMU VNC listener binds loopback (`127.0.0.1`) with a per-boot
  password; the password only travels to the browser via the owner-gated
  preflight, and a failure to generate it refuses the start. The RFB port is
  not reachable from the LAN at all. Console sessions are audited and
  refused while the audit log is degraded.

## Chart values

| Key | Default | Meaning |
| --- | --- | --- |
| `virt.enabled` | `true` | Deploy the supervisor + wire the API client. |
| `virt.image` | `ghcr.io/aessemops/naslos-vmd:0.9.1` | Tenth CI image (buddy-receiver is the eighth, `naslos-files` the ninth); one of the 9 digest-pinned chart images in released packs (FR-INSTALL-13). |
| `virt.tls.enabled` | `true` | Chart-generated vmd TLS + API CA pin. |
| `virt.tokenSecret` | `""` | Bring-your-own Secret (needs a `token` key). |
| `virt.vnc.firstDisplay` / `displays` | `1` / `16` | VNC display range (ports 5901..5916); bounds concurrent consoles. |
| `virt.lanBridges` | `[]` | LAN bridge allow-list (FR-VMT-04): bridge-name strings (1-15 chars, `[a-z][a-z0-9._-]*`). Non-empty renders the `naslos-vmd-bridge-conf` ConfigMap (`/etc/qemu/bridge.conf`, `allow <name>`) and `VMD_LAN_BRIDGES`; empty refuses LAN mode. The bridge must already exist as a Talos `BridgeConfig` link. The production/installer overlays keep this empty. |
| `api.virtConsole.*` | 4 h / 10 min / 4 | Console bridge session caps. |
| `api.vmsFile` | `/var/lib/naslos/vms.json` | Records on the state PVC, next to shares/apps. |

## Live drill (operator)

The full gate from the plan, for the record:

1. `make install-vm` (vmd image built + pushed first).
2. `GET /api/virt/capabilities` → `kvm: true`, NICs listed.
3. Import a tiny cloud image by URL (`POST /api/virt/images/import`) → it
   appears in `<pool>/vms/isos`; a private-URL import is refused.
4. Create a VM from it (cloud-init on, one SSH key), autostart off →
   dataset `<pool>/vms/<name>` exists with the declared quota.
5. Start → state `running`, console connects via the browser, `qemu.log`
   exists, port forward answers on the node (NAT mode).
6. Secure Boot: `GET /api/virt/capabilities` reports `secureBoot: true`;
   create/edit a UEFI VM with `secureBoot` on, start a signed installer, and
   confirm the guest reports Secure Boot enabled (`mokutil --sb-state`, or
   `dmesg | grep -i secure` for a Linux guest). A `secureBoot` request on an
   image without the firmware pair must fail with an actionable error.
7. Stop (graceful ACPI), snapshot, restore with `?confirm=<name>` and a
   typed VM-name prompt (refuses while running and destroys newer snapshots),
   force stop, delete with `?confirm=<name>` and a typed-name prompt → dataset
   destroyed.
8. TPM 2.0: `GET /api/virt/capabilities` reports `tpm: true`; create/edit a
   UEFI VM with `tpm` on, start it, and confirm the guest sees a TPM
   (`ls /dev/tpm*` in Linux, or `tpm.msc` in Windows). The state persists in
   `<dataset>/tpm/` across a stop/start, a ZFS snapshot captures it, and the
   `swtpm` process exits when the VM stops. A `tpm` request on an image
   without `swtpm` fails with an actionable error.
9. Disk import/export: import a small cloud image into the library, stop a VM,
   `POST /api/virt/vms/{name}/disk/import {source:"isos/<file>"}` → the disk
   is replaced and the VM boots it; `GET /api/virt/vms/{name}/disk/export`
   downloads a qcow2/raw copy while stopped and is refused while running.
10. Kill the vmd pod → its QEMU children die with it (they live in the pod's
   PID namespace); the API watcher notices the supervisor's return and
   re-pushes the desired state, so desired-running VMs restart — an
   explicitly stopped VM stays stopped. A killed QEMU raises
   `vm_exited_unexpected`.
11. **LAN mode (FR-VMT-04e — owed, operator/hardware-gated)**: create a
   pre-existing bridge on a second NIC (option A) or a VLAN sub-interface
   (option B) — the optional pack member `machine-config/vm-lan-bridge.yaml`
   or the day-2 runbook in [vm-lan-bridge.md §6](vm-lan-bridge.md#6-safe-rollout-on-a-remote-single-nic-node) —
   then set `virt.lanBridges` to the bridge name. `GET
   /api/virt/capabilities` must report the bridge under `bridges` with
   `lanReady: true`. Create a Linux guest in LAN mode; confirm it gets a
   DHCP lease from the LAN router (the shown stable MAC matches the lease),
   the guest is reachable from another LAN host, port forwards are rejected
   (`422`) and the UI hides them, NAT VMs still work, the node/UI stay
   reachable, and the bridge/mode change on a running VM restarts it. Point
   `virt.lanBridges` at a missing bridge to confirm the legible `409` and
   that no QEMU process starts. Repeat on Windows 11 only with UEFI + Secure
   Boot + TPM (`tpm`); record the evidence and then FR-VMT-04e leaves
   `[OPEN]`.

## VNC console exposure

The vmd pod is hostNetwork because VM NAT host forwards must bind the node's
ports, but VNC is not one of them: vmd binds each QEMU console to `127.0.0.1`
and streams it through the authenticated `/api/ws/vm/<name>/vnc` WebSocket.
The chart exposes only the headless 9091 Service, runs vmd in the privileged
workload namespace with `hostPID`/`hostIPC` off and no service-account token,
and does not publish a 5900-range port. The pod deliberately has no memory
limit: QEMU children count against its cgroup, so a limit below the sum of the
declared guest memory (plus overhead) would OOM-kill running VMs; size the node
for that sum instead. A future per-VM memory limit belongs with the VM spec
(WP-03), not a static pod limit.
