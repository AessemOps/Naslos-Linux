# File browser, share links and per-dataset search (`FR-FILE`)

Status: **A1 skeleton implemented; A2/B1/C user features remain `[OPEN]`.**

A0 proved the security primitives and SQLite/RAG costs on a scratch VM
([file-browser-rag-spike.md](file-browser-rag-spike.md)); the requirements are
`FR-FILE` in [spec.md](spec.md) §3.21–§3.23. This document describes the A1
broker and its deployment. The web file browser, share links, trash UI,
upload/download routes, and per-dataset RAG are not implemented yet.

## Architecture

```
browser ─▶ naslos-api (naslos)
                │  HTTPS + bearer token, CA pinned (FILES_TOKEN/FILES_CA_FILE)
                ▼
        naslos-files (naslos-privileged, pod-network Service :9092, never hostNetwork)
          │ root broker, minimal caps, read-only rootfs, /var/mnt RW HostToContainer
          ├─ identity resolver ──▶ OpenLDAP :636 (per request, cache ≤60 s)
          ├─ one worker process per identity (uid/gid/groups dropped, caps zero, NNP=1)
          └─ openat2 relative to dataset root GUID (BENEATH|NO_SYMLINKS|NO_MAGICLINKS|NO_XDEV)
```

- Crate: `rust/files/` (`naslos-files`), image `files/Dockerfile`
  (`ghcr.io/aessemops/naslos-files`).
- Shared identity client and primary-group helpers live in `rust/identity/`
  (`naslos-identity`), used by both the API/Samba renderer and the broker.
- Chart: `files-deployment.yaml` (Deployment, Service, ServiceAccount),
  `files-token.yaml`, `files-tls-secret.yaml`, and the files ingress/egress
  NetworkPolicies. Configuration is under the `files.*` values.
- The broker never exposes `hostNetwork`; the API reaches it through the
  `naslos-files` ClusterIP Service in the workload namespace.

### A1 endpoints

All `/api/...` routes require `Authorization: Bearer <FILES_TOKEN>`; `/health`
and `/ready` are public probes.

| Route | Purpose |
| --- | --- |
| `GET /health` | liveness |
| `GET /ready` | readiness (datasets root present) |
| `POST /api/v1/identity/resolve` | resolve one uid through LDAP (cache ≤60 s, enabled check, POSIX id range) |
| `POST /api/v1/datasets/visible` | apply visibility rules and worker root-open probes to an agent dataset list |
| `POST /api/v1/quiesce` | stop dataset jobs, end workers and close their files before maintenance |
| `POST /api/v1/resume` | clear quiesce state and run deferred cleanup after unlock |
| `POST /api/v1/naslos/ensure` | lazily create/verify `.naslos/` (`index` or `trash/<uid>`) |

A2 will add the `/api/files/*` API routes, streaming downloads/uploads, trash,
share links and the browser UI (`FR-FILE-08` onward stay `[OPEN]`).

## Security

### Broker container

- Root with the minimum capability set: `CHOWN`, `DAC_OVERRIDE`, `FOWNER`,
  `KILL`, `LINUX_IMMUTABLE`, `SETGID`, `SETPCAP`, `SETUID`; all other caps
  dropped, `allowPrivilegeEscalation: false`, `RuntimeDefault` seccomp.
- Read-only root filesystem, `/tmp` emptyDir, `/var/mnt` read-write with
  `mountPropagation: HostToContainer` so newly mounted datasets appear without a
  restart.
- Network: ingress allowed only from the `naslos-api` pod on TCP 9092;
  `naslos-files` is excluded from the shared privileged-namespace egress and
  Cilium host-egress policies, so its dedicated policy (cluster DNS and
  OpenLDAP :636 only) is the effective egress bound — no Internet path.
- TLS is on by default: the chart generates `naslos-files-tls` in the workload
  namespace and a CA-only `naslos-files-tls-ca` in the API namespace, exactly
  like vmd. The API refuses an `https://` URL without `FILES_CA_FILE`.
- The bearer token lives in `naslos-files` in both namespaces (a secretKeyRef
  cannot cross namespaces) and is compared in constant time.

### Worker isolation (`FR-FILE-02`)

The broker never switches identity per thread. It keeps one child process per
identity (`naslos-files --files-worker`). Worker mode is dispatched
synchronously before Tokio creates any runtime threads, so the per-thread drop
sequence covers the whole worker; a changed `uidNumber` gets a new worker.
Each child applies the A0 drop sequence before any user path:

1. `prctl(PR_SET_NO_NEW_PRIVS, 1)`.
2. Drop every capability from the bounding set with `PR_CAPBSET_DROP` while
   still privileged.
3. `setgroups` (supplementary gids), `setresgid`, `setresuid`.
4. `capset` all zero and clear the ambient capability set.
5. `umask(0007)` matching Samba.
6. Verify `/proc/self/status`: uid/gid/groups match, all `Cap*` sets zero and
   `NoNewPrivs: 1`; a mismatch fails closed before any path is opened.

An identity is resolved through LDAP on each request with a 30 s cache
(never above the 60 s cap). `get_posix_ids` supplies the numeric ids,
`get_person().groups` the groups and `group_gid()` the gid mapping; the
primary-group helpers are shared with Samba's `render_group`. Disabled
accounts, uid/gid 0 and uid < 10001 are refused. LDAP failure fails closed
(no expired cache is served).

Known residual: the first LDAP user may share uid 10001 with the app/share
service account; this already applies over SMB and is documented rather than
changed.

### Path safety (`FR-FILE-04`)

- Requests carry a dataset GUID and a relative path; the path is normalized
  before use or audit (`dir/../file` becomes `file`; any escape fails).
- Resolution uses `openat2` relative to the dataset root with
  `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS | RESOLVE_NO_XDEV`.
  `NO_XDEV` refuses nested datasets and the `.zfs` snapshot mountpoint instead
  of serving them as empty folders.
- Absolute paths, backslashes, NUL, `.zfs` and `.naslos` components are
  refused. Symlinks are listed/shown but never followed.
- Nested datasets are separate roots; each has its own GUID and root probe.

## Dataset visibility (`FR-FILE-05`)

The API supplies the authoritative dataset metadata from the agent. The broker
hides:

- the Buddy receive dataset (configured by the API);
- `<pool>/vms` and app storage `<pool>/apps` subtrees;
- zvols (block volumes);
- `.zfs` and any `.zfs`/`.naslos` path component;
- pool roots, unless the pool root is the target of a share.

Locked datasets (`keystatus=unavailable` while encrypted) are shown as locked
with no access. Unknown lock state means no access and is omitted. Non-admins
see only roots their worker can open; admins get the same ACL probe result
plus visibility of inaccessible metadata (no permission bypass — admins change
ACLs instead).

## `.naslos/` internal state (`FR-FILE-06`)

Layout at each dataset root:

```
.naslos/            root-owned, mode 0711, immutable flag
.naslos/index/      root-owned, mode 0700
.naslos/trash/      root-owned, mode 0711
.naslos/trash/<uid>/ mode 0700, owned by the user (uid:gid)
```

- Created lazily on first indexing or trash use; never pre-created. `index/` and `trash/` are created with `.naslos/` (before the immutable flag is set, which would block new top-level entries), and `trash/<uid>/` is created on first trash use for that user.
- `.naslos/` itself is root-owned and gets `FS_IMMUTABLE_FL` (requires
  `CAP_LINUX_IMMUTABLE`), so a user with write access to the dataset root
  cannot rename or replace it, while its subfolders remain writable. All
  broker operations on `.naslos/` are descriptor-relative (`openat2` with
  `RESOLVE_NO_SYMLINKS|NO_XDEV`, `mkdirat`, `fchmod`, `fchown`, ioctl on the
  open fd), and the dataset root is resolved with `open_dataset_root` first;
  a symlinked parent or `.naslos` substitution cannot redirect a privileged
  operation. Trash requires both the user's `uid` and `gid`.
- Must not be a child dataset or mountpoint; the broker refuses a symlink,
  wrong ownership or a different `st_dev`.
- If the immutable flag is unavailable, ownership is verified on every open and
  a bad `.naslos/` is recreated (the state is rebuildable).
- It inherits the dataset's encryption and lock state. It is hidden in the
  browser and vetoed in Samba (`veto files = /.naslos/`,
  `delete veto files = no`). **It is visible over NFS** and is included in
  snapshots, replication and backups — exclude or ignore it there by policy.

## Quiesce hook (`FR-FILE-07`)

The A0 spike showed `zfs rollback` succeeds with an open SQLite handle and
leaves old and new readers on different data; a quiesce hook is mandatory.

- Before lock, rollback, destroy (including its forced-unmount ladder), promote
  and pool destroy/export (including setup start-fresh and VM dataset
  destroy/rollback), the API calls `POST /api/v1/quiesce` on the broker.
  The broker records the quiesced state, stops tracked jobs for the dataset,
  ends all worker processes (closing their open files), and gates worker
  spawns/probes and `.naslos/ensure` on the quiesced set until `resume`.
  If the broker is configured and unreachable — or misconfigured (e.g. an
  `https://` URL without `FILES_CA_FILE`) — the maintenance operation fails
  with 503 rather than racing open handles; only fully unconfigured
  (`FILES_TOKEN`/`FILES_BASE_URL`/`FILES_CA_FILE` all unset) treats the hook
  as absent.
- After a successful unlock, the API calls `POST /api/v1/resume`; A1 records
  the resume hook, and A2 will run `.part` cleanup and any deferred rebuild
  there.
- In A1 there are no UI upload/move jobs yet; the job registry and quiesce
  endpoint are in place for A2.

## Deployment and operations (A1)

- `files.image.repository/tag/digest` in `values.yaml`,
  `values-installer.yaml` and `values-vm.yaml`; `scripts/pin-installer-values.py`,
  the release workflow digest/stale maps, `scripts/audit.sh`, and the Makefile
  all include the image (9 chart images).
- **Operator action on the first release:** make the new
  `ghcr.io/aessemops/naslos-files` GHCR package **public**, like the other
  chart packages; the provisioned node has no imagePullSecret. No release has
  been cut and the broker is not deployed to the production node by A1.
- The chart generates `naslos-files` (token) and `naslos-files-tls` /
  `naslos-files-tls-ca`. Because Secrets cannot cross namespaces,
  `openldap-secrets.yaml` also renders `naslos-files-ldap` in the workload
  namespace with only the LDAP service-account password and the pinned CA
  (`api.ldapCA`). The broker dials the cross-namespace FQDN
  `naslos-openldap.<release-ns>.svc.cluster.local`; the OpenLDAP certificate's
  SANs include that FQDN. Existing installations whose `naslos-openldap-tls`
  was generated before that SAN was added must rotate the OpenLDAP TLS secret
  (delete `naslos-openldap-tls` and rerun the bootstrap Job) so the broker's
  pinned TLS verification succeeds.
- Health: `curl -sk https://naslos-files.<workload-ns>.svc.cluster.local:9092/ready`
  from a trusted pod; do not expose port 9092 outside the cluster.

## A1 limitations / follow-ups

- No `/api/files/*` routes or UI; browser, share links, trash UI and RAG remain
  `[OPEN]` (A2/A3/B1/C).
- Quiesce ends all workers and stops tracked jobs; per-dataset worker pinning
  and `.part` cleanup/rebuild arrive with the A2 job store.
- `.naslos/` creation is exposed as a broker endpoint and unit-tested; the
  trash/index callers arrive with A2/A3/B1. `.naslos/` is visible over NFS.
- The immutable flag needs a filesystem that supports `FS_IOC_SETFLAGS` and
  `CAP_LINUX_IMMUTABLE`; if unavailable the ownership-check fallback applies.
