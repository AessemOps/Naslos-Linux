# Operations

Day-2 topics: backups, restore, common failures. For the household-facing
walkthrough, see the [user manual](user-guide.md).

## OpenLDAP backup

`naslos-openldap-backup` CronJob:

- Runs daily at **03:00 UTC**.
- Exports config (`slapcat -F /etc/ldap/slapd.d -n 0`) and data (`… -n 1`) to
  `/backups/ldap` on a dedicated `naslos-openldap-backups` PVC (`openldap.backup.size`,
  default 2Gi). It is deliberately not the config volume: a few retained dumps
  could fill the 100 MiB volume slapd itself needs.
- Retains the last **7** backups.

### Manual backup

```bash
kubectl exec -n naslos statefulset/naslos-openldap -- \
  slapcat -F /etc/ldap/slapd.d -n 1 > backup.ldif
```

### Restore

`slapadd` must never run against a live slapd: it rewrites the mdb database
files underneath the running server and corrupts the directory. The restore is
offline end to end: capture a fresh dump, stop the StatefulSet, restore into
the (now exclusively owned) data volume from a one-off pod, then start it
again. The API reconnects automatically on its next operation; users cannot log
in (and the UI's authenticated calls fail) while slapd is down.

1. **Take a fresh dump first.** A manual Job copied from the backup CronJob
   runs `slapcat` against the live server and mounts the same PVCs; it must run
   before the StatefulSet is stopped. After the scale-down there is no slapd
   pod left to `kubectl exec` into, so the backup cannot be taken then.

```bash
BACKUP_JOB="openldap-backup-restore-$(date +%s)"
kubectl -n naslos create job --from=cronjob/naslos-openldap-backup "$BACKUP_JOB"
kubectl -n naslos wait --for=condition=complete "job/$BACKUP_JOB" --timeout=300s
```

2. **Stop the only writer.**

```bash
kubectl -n naslos scale statefulset/naslos-openldap --replicas=0
kubectl -n naslos wait --for=delete pod/naslos-openldap-0 --timeout=120s
```

3. **Run the restore pod** with the same two PVCs the StatefulSet uses plus the
   backups PVC. `slapadd` must run as the image's `openldap` user so the created
   files keep the ownership slapd expects:

```bash
kubectl -n naslos apply -f - <<'EOF'
apiVersion: v1
kind: Pod
metadata:
  name: naslos-openldap-restore
spec:
  restartPolicy: Never
  securityContext:
    runAsUser: 101
    runAsGroup: 101
    fsGroup: 101
    runAsNonRoot: true
  containers:
    - name: restore
      image: ghcr.io/aessemops/naslos-openldap:<version>
      command: ["sleep", "infinity"]
      securityContext:
        allowPrivilegeEscalation: false
        readOnlyRootFilesystem: true
        capabilities:
          drop: [ALL]
      volumeMounts:
        - name: data
          mountPath: /var/lib/ldap
        - name: config
          mountPath: /etc/ldap/slapd.d
        - name: backups
          mountPath: /backups
  volumes:
    - name: data
      persistentVolumeClaim:
        claimName: data-naslos-openldap-0
    - name: config
      persistentVolumeClaim:
        claimName: config-naslos-openldap-0
    - name: backups
      persistentVolumeClaim:
        claimName: naslos-openldap-backups
EOF

# 4. Archive the old mdb environment. slapadd -n 1 must write a fresh
#    database: it rejects duplicate DNs, would otherwise keep entries deleted
#    since the backup, and cannot open a corrupt old environment. The moved
#    files are the rollback point if the new dump turns out to be wrong.
kubectl -n naslos exec naslos-openldap-restore -- sh -c '
  cd /var/lib/ldap
  for f in data.mdb lock.mdb; do
    if [ -f "$f" ]; then mv "$f" "$f.pre-restore-<timestamp>"; fi
  done'

# 5. Restore the data.
kubectl -n naslos exec naslos-openldap-restore -- \
  slapadd -F /etc/ldap/slapd.d -n 1 -l /backups/ldap/data_<timestamp>.ldif

# 6. Start the server again and remove the helper pod.
kubectl -n naslos delete pod naslos-openldap-restore
kubectl -n naslos scale statefulset/naslos-openldap --replicas=1
kubectl -n naslos rollout status statefulset/naslos-openldap
```

**Only when `cn=config` was lost** (a data-only restore against a valid config
volume is the normal case) restore the config *before* step 4: `slapadd -n 0`
also refuses existing entries, so archive the old config tree first, then load
the config dump and continue with the data steps above.

```bash
kubectl -n naslos exec naslos-openldap-restore -- sh -c '
  mkdir -p /backups/ldap/config-pre-restore-<timestamp>
  find /etc/ldap/slapd.d -mindepth 1 -maxdepth 1 \
    -exec mv {} /backups/ldap/config-pre-restore-<timestamp>/ \;'
kubectl -n naslos exec naslos-openldap-restore -- \
  slapadd -F /etc/ldap/slapd.d -n 0 -l /backups/ldap/config_<timestamp>.ldif
```

**Rollback:** before scaling up, delete the files the restore created
(`data.mdb`, `lock.mdb`, and the restored `cn=config` tree if the config restore
ran) and move the `*.pre-restore-<timestamp>` archives back into place. The
`naslos-openldap-backups` PVC keeps the dumps, not the old environment.

### Sizing and limits

`openldap.dataSize`, `openldap.configSize` and `openldap.storageClassName`
are install-time settings: the StatefulSet's `volumeClaimTemplates` create the
PVCs once, so editing them on an existing install does not resize or move the
volumes (grow the PVC with its storage class first). The mdb map limit is also
fixed at directory initialisation: `olcDbMaxsize` is 1 GiB in
`openldap/image/entrypoint.sh`, so a larger `dataSize` alone does not raise
the database limit.

### Memory use

slapd allocates its connection table from `getdtablesize()` (roughly 650 bytes
per descriptor). The container runtime's default `RLIMIT_NOFILE` of 1048576
therefore made an otherwise idle slapd reserve ~666 MiB, which looked like a
leak and could trip the pod memory limit. The image entrypoint caps the soft
limit at 8192 before starting slapd, so idle RSS is in the low tens of MiB.
Do not raise `ulimit -n` back to the runtime default in the image or in a live
patch; verify the result with:

```bash
kubectl -n naslos exec statefulset/naslos-openldap -- sh -c 'p=$(pidof slapd); grep -E "^(VmRSS|RssAnon|RssFile):" /proc/$p/status; grep "Max open files" /proc/$p/limits'
```

The first line is the slapd child, not PID 1 (the entrypoint shell). A healthy
idle value is tens of MiB with a soft `Max open files` of 8192, not hundreds of
MiB with 1048576.

## Cloud backup

Cloud backup (S3-compatible, [cloud-backup.md](cloud-backup.md)) is configured
from **Backups → Cloud** or `/api/cloud/*`. Day-2 checks:

- **Destination health.** `POST /api/cloud/destinations/{id}/test` returns
  `{ok, category?, conditionalCreate}`. `auth` means the key was rejected,
  `bucket` a missing bucket/permission, `region` a wrong region, `tls` a
  certificate/hostname problem, `blocked-address` a private host that is not in
  `networkPolicy.cloudPrivateEndpoints`, and `network`/`dns` a connectivity
  problem. Re-test after changing the endpoint, bucket or credentials (the
  conditional-create capability is re-learned).
- **Stored chains.** `GET /api/cloud/chains?destination=<id>&source=<dataset>`
  lists signed links newest first. An empty list with a passing test usually
  means the wrong `prefix` or a different identity (the signatures would not
  verify).
- **Jobs.** `GET /api/cloud/jobs` shows running work first. A restart forgets
  in-memory jobs but never a published chain. `DELETE /api/cloud/jobs/{id}`
  cancels cooperatively; a send keeps its resume state and snapshot.
- **Verify.** Run `POST /api/cloud/verify` with `mode:"structure"` after a
  backup (no egress) and occasionally with `"content"` (one full download).
  Both report every `missingIndices`/`badIndices` entry.
- **Retention.** `keepLineages` is per source; old lineages are deleted only
  when a newer lineage has a full. Local `naslos-cloud-` snapshots are pruned
  per destination. Use a versioned/immutable bucket if you need protection from
  an accidental delete.
- **Credentials.** The Secret is `naslos-cloud-cred-<id>` in
  `datasetEncryption.keysNamespace`. It is never returned by the API; export it
  with `kubectl` if you manage keys externally. A destination Naslos created is
  deleted with its Secret only when the managed-by label is present.
- **Disaster recovery.** The identity + KEK are required to read the bucket, and
  a raw (encrypted-source) chain also needs the dataset key. Export them now and
  follow the fresh-NAS runbook in
  [cloud-backup.md#disaster-recovery](cloud-backup.md#disaster-recovery).

## Dynamic DNS credential migration (apps namespace → `naslos-keys`)

DDNS provider credentials used to be written to `naslos-apps`. User apps and
arbitrary Helm charts run there and the Helm identity can `get`/`list` Secrets
in that namespace, so a chart could read or mount them. Credentials now live in
the key-custody namespace (`datasetEncryption.keysNamespace`, default
`naslos-keys`), beside dataset keys and cloud credentials.

The API migrates an existing install by itself on first start after the
upgrade (and again before the first credential read): for each entry whose
Secret exists only in the apps namespace it copies the Secret into
`naslos-keys` (create-only, same keys), verifies the copy, then deletes the
apps-namespace copy — only when Naslos created it (the
`app.kubernetes.io/managed-by=naslos-api` label or the `naslos-ddns-<id>` name
pattern), and only when the keys-namespace copy holds every credential *key* of
it, so a partial write never retires the last complete copy. A differing value
is the newer, post-upgrade one and does not block the delete. A Secret you
provisioned yourself is copied byte for byte but left in place. The step is
idempotent, a keys-namespace copy wins, and the log names entry ids and Secret
names but never values.

Day-2 checks after upgrading:

```bash
# One Secret per entry, now in the key-custody namespace.
kubectl -n naslos-keys get secret -l naslos.io/ddns-entry
# The apps-namespace leftovers are gone (operator-provisioned ones remain).
kubectl -n naslos-apps get secret | grep naslos-ddns- || true
# The reconcile loop is healthy.
curl -sk https://naslos.local/api/ddns | jq '.entries[] | {id,lastStatus,lastError}'
```

An operator-provisioned `credentialsSecret` must now exist in `naslos-keys`
and still start with `naslos-`; a name that only exists in the apps namespace
is refused with 400. Domain and cert-manager credentials are unchanged: they
must stay in the apps namespace because the Issuer references them by name.

## Upgrading

### From the web UI (installer-provisioned nodes)

Settings → **System** shows the running Naslos, chart, Talos and Kubernetes
versions. **Check now** verifies the newest eligible release pack (sha256 plus
every member checksum) and offers one step at a time:

1. **Naslos** — runs the target release's API image in an upgrader Job. It
   snapshots etcd, converges local-path/cert-manager, `helm upgrade --reset-values`
   from the new pack, keeps only the installer overrides (`domain`, `sso.domains`,
   `shares.discovery.name`, `openldap.host`, `api.talosConfigSecret`, the three
   `networkPolicy` CIDRs), waits for the core workloads and verifies every image
   digest. On failure it rolls Helm back to the previous revision.
2. **Talos** — `talosctl upgrade` to the pack's pinned installer image; the node
   reboots and the operation resumes afterwards. A/B rollback is detected and
   reported as `failed`.
3. **Kubernetes** — `talosctl upgrade-k8s --to <pin>` (dry-run first). There is
   no automatic rollback.

The operation lock and progress live in the `naslos-system-operation`
ConfigMap, so an API restart or node reboot does not lose them. The UI keeps
polling and shows "node rebooting, reconnecting…" during the Talos step.

A `make install-vm` deployment is not web-upgradable; the page shows the
versions and points at `make install-vm`.

### Rebooting the node (not an upgrade)

Settings → **System** → **Reboot node** asks for `reboot` and then runs
`talosctl reboot` through the API. A reboot and an upgrade both return `409`
while an app job, Buddy send, cloud backup, local replication stream or
synchronous Buddy restore is in flight, so a transfer is never cut mid-stream.
Shares and apps are offline until the node returns; the page polls
`/api/system/version` and shows "node rebooting, reconnecting…". Unlike the
upgrade operations this works on `make install-vm` nodes too and does not write
the operation ConfigMap.

### From the CLI (bootstrap or no UI access)

Run the installer against the existing state with `--resume`:

```bash
read -rs NASLOS_ADMIN_PASSWORD && export NASLOS_ADMIN_PASSWORD
naslos-install --resume --node-ip <node> --domain <domain> --admin-user <uid> \
  --install-disk <disk> --confirm-wipe <disk>
```

`--resume` re-runs the Helm step when the deployed chart is older than the
pack's, which is the path from a 0.2.x node to the first web-upgradable release.
The admin password is only required while the `admin` step is still pending.

### 0.9.1 rollout notes (Talos v1.15.0)

0.9.1 moves the Talos pin from v1.14.8 (the 0.7.90 release pin; the production
node was still running v1.14.7 before this upgrade) to **v1.15.0** (Kubernetes
stays **v1.37.0**, Cilium stays **v1.20.2**; the schematic ID is unchanged,
`e9b08940…0c21`, which Image Factory resolves to `zfs 2.4.5-v1.15.0` +
`netbird 0.85.0`). The installer image is now the platform-specific
`factory.talos.dev/metal-installer/<schematic>:<version>`; the legacy
`/installer/` path is deprecated.

- **Config migration:** Talos 1.15 emits `EtcdCAConfig` +
  `EtcdMemberConfig` documents and rejects a legacy `cluster.etcd` block
  alongside them. Both bootstrap patches now carry an `EtcdMemberConfig`
  document (`advertisedSubnets`/`listenSubnets`); existing nodes keep their
  saved config, which validates on 1.15.
- **Preflight:** `talosctl get volumestatus` must show STATE/EPHEMERAL/TPM
  `ready` (CRI waits on the TPM lock, also in 1.14.9); take an etcd snapshot
  and quiet writable app/Buddy/cloud/scrub jobs first. Upstream recommends
  passing through v1.14.9 before the minor jump on a manually upgraded node.
- **Upgrade:** `talosctl upgrade --image
  factory.talos.dev/metal-installer/e9b08940…0c21:v1.15.0 --wait=true
  --drain=false` (no `--preserve`/`--force` in the 1.15 LifecycleService path;
  `--image` is mutually exclusive with `--talos-version`/`--schematic-id`).
  The new path pulls+installs synchronously before reboot; allow ample
  `TALOS_TIMEOUT`. After reboot patch `machine.install.image` to the
  `metal-installer` v1.15.0 reference (`--mode=no-reboot`) when upgrading by
  hand.
- **Post-upgrade:** expect kubelet image GC to move to 75/65% defaults on a
  >75% disk; ZFS pools re-import on boot; `netbird 0.85.0` carries the
  iptables-tooling fix for Cilium coexistence. Verify `talosctl get version`,
  `extensions`, `volumestatus`, pools, pods, `/api/health` and
  `/api/system/version`.
- **Rollback:** Talos A/B `talosctl rollback` returns to the previous
  Talos slot (the production node's pre-upgrade v1.14.7, or the v1.14.9
  checkpoint if one was installed) with pools intact; chart rollback
  `helm -n naslos rollback naslos <previous>`; restore etcd only from the
  pre-upgrade snapshot if the control plane is gone.
- **Follow-up:** Kubernetes 1.38.0 + Cilium 1.21 is a separate release gated on
  Cilium 1.21.0 GA; the inline Cilium manifest lives in existing nodes' saved
  machine config, so updating it requires an explicit `apply-config` before
  `upgrade-k8s`.
- **Rolled out (2026-12-31):** production went v1.14.7 (old ZFS-only
  schematic) → v1.14.9 checkpoint with the NetBird schematic → v1.15.0, chart
  0.9.1 revision 98, with the legacy saved `cluster.etcd` config pinned to the
  LAN subnet via a no-reboot patch; see `AI_Handoff.md` for the verification
  results.

### 0.9.0 rollout notes

The 0.9.0 wave adds the `naslos-files` broker and `/api/files/*`, the `/files`
UI, download-only share links (off by default), admin-only AI model
connections with no Helm toggle, per-dataset extraction/indexing (C2, off by
default) and permission-checked `/search` plus streamed cited Ask (C3). The
0.9.0 wave is **tagged and released as `v0.9.0`** (2026-12-31) and was
superseded by `v0.9.1` and then `v0.9.2`, which is **deployed on the production
node** (Helm revision 99, Talos v1.15.0, Kubernetes v1.37.0; the production
live Playwright run reported 156 passed / 0 failed / 179 skipped). The
0.9.0/0.9.1 live feature drills, the scratch installer N-1→N / rollback /
fresh-install drills, and the 1.0.0 candidate gates are still pending and are
tracked in [1.0.0-candidate.md](1.0.0-candidate.md). Release and deploy
checklist:

- the `ghcr.io/aessemops/naslos-files` GHCR package is **public** like the
  other 8 chart packages (9 chart packages total), and `INSTALLER_DISPATCH_TOKEN`
  is configured;
- the same-version `naslos-v0.9.2` installer was published (never an
  installer-only patch); the release workflow attaches the pack and dispatches
  the installer rebuild, but does not deploy;
- take an etcd snapshot and back up `/var/lib/naslos` (and the Buddy KEK) first;
- rotate `naslos-openldap-tls` on existing nodes so its SAN includes the
  cross-namespace OpenLDAP service FQDN
  `naslos-openldap.<release-ns>.svc.cluster.local` ([files.md](files.md)).
  Done on the production node with 0.9.2. Back up the Secret, delete it, then run
  the Helm upgrade, which generates a new CA and certificate. No workload restarts
  on the Secret change alone:
  - OpenLDAP, the API and the broker restart only when the upgrade also changes
    their image. Otherwise, while the upgrade waits on the bootstrap hook, run
    `kubectl -n naslos rollout restart sts/naslos-openldap` from a second
    terminal (the hook cannot verify the old certificate against the new CA),
    then restart `deploy/naslos-api` and, in the workload namespace,
    `deploy/naslos-files`;
  - Authelia never restarts by itself: always delete the `naslos-authelia-0` pod
    afterwards, or it keeps trusting the old CA;
- plan the operator-supplied model connection: Naslos bundles no model runtime
  or GPU, so configure either cloud API keys (OpenAI, Mistral, Gemini,
  OpenRouter) or a local Ollama/OpenAI-compatible server reachable from the
  API (LAN `nodeCIDR` or an app-namespace Service with the explicit
  private-network opt-in);
- after deploy, verify `deploy/naslos-files` readiness, `/api/health`, and the
  Files/Share links/Model connections/Dataset indexing/Search flows. Share
  links and indexing stay off, and connections need operator keys, until an
  admin configures them; enabling indexing or Ask against a cloud provider
  requires a dry scan, explicit provider+dataset consent (including the
  separate cloud answer consent), and honours the optional monthly token cap
  and the chunk cap. Encrypted datasets show the "text leaves the encrypted
  boundary" warning.

Node-settings schema v9 adds `ai.datasets[]` (indexing settings and cloud
consent) on top of v8's `shareLinks` and `ai` sections and writes a
pre-migration backup; see the rollback notes below before returning to an
older API.

### Share links and node-settings schema rollback

Share links are off after an upgrade until an admin enables them in **Settings
→ Share links** (or `PUT /api/system/settings` with `shareLinks.enabled`). The
isolated listener is `naslos-api` port `8081` (`SHARE_LINKS_LISTEN`); only `/s/*`
is served there, and the chart routes `https://<naslos host>/s/<token>` to it
with a LAN+NetBird `ipAllowList` (no Authelia bypass on `/api`). Public reach
`https://share.<domain>/s/<token>` is an admin opt-in that requires a managed
domain with public app records (`appRecordsDdnsEntry`) and no installed app
using the reserved `share` host label; the API renders its route in the apps
namespace and reconciles its CNAME with FR-DNS-09 ownership/conflict rules.
Disabling share links withdraws public reach and disables every link at once.

Share-link state is `/var/lib/naslos/share-links.json` (mode `0600`, atomic
write). It contains only token hashes and Argon2id password hashes, never the
plaintext link URL. A JSON parse failure copies the corrupt bytes aside to
`share-links.json.corrupt-*` (a diagnostic copy, **not** a valid restorable
backup); a read I/O error is recorded without copying the file. Either way the
store fails closed: management writes and `/s/*` access are refused until
repaired. Repair or replace the file (move the bad file aside for a fresh empty
store, or restore a known-good copy) and then **restart `naslos-api`** so the
store reloads; replacing the file at runtime does not clear the recorded load
error. Tokens are not recoverable — a lost URL is replaced by creating a new
link.

Node-settings schema v8 adds `shareLinks`; schema v9 adds `ai.datasets[]`
(per-dataset indexing settings and cloud consent, FR-RAG C2). The automated
upgrader snapshots `node-settings.json` before applying a Helm upgrade and
restores that snapshot (or the newest `node-settings.json.pre-migrate-*` backup)
before running `helm rollback`. A manual rollback across one schema step
requires restoring the pre-migrate `node-settings.json` backup (or
editing the newer section out and lowering `"version"` by one) **before** the
older API starts; it otherwise fails closed on the newer schema. For v8→v7
remove `shareLinks` and set `"version": 7`; for v9→v8 remove `ai.datasets` and
set `"version": 8`. User files, `share-links.json`, `.naslos/index/` and other
state are untouched by the rollback; older builds ignore them, and indexing
defaults off after upgrading again (the index is rebuildable from files).

### Manual recovery

- **Naslos Helm rollback**:
  ```bash
  kubectl -n naslos helm history naslos
  kubectl -n naslos helm rollback naslos <previous-revision> --wait
  ```
  The upgrader does this automatically; do it by hand only if the Job itself
  failed or the API is gone.
- **Rolling back across node-settings schema v8/v9 (FR-RAG C1/C2 / FR-FILE-18)**:
  v8 adds the `ai` model-connection section; v9 adds `ai.datasets[]`
  per-dataset indexing settings and cloud consent. A v8 (N-1) API refuses
  version 9 and reports node settings unreadable without overwriting the file;
  pre-v8 APIs refuse v8 too. Before rolling back to a build without C2,
  restore the v8→v9 pre-migrate backup (or remove `ai.datasets` and set
  `"version": 8`); to roll back to a pre-C1 build, restore the v7→v8 backup:
  ```bash
  kubectl -n naslos exec deploy/naslos-api -- sh -c \
    'ls -1 /var/lib/naslos/node-settings.json.pre-migrate-*'
  # copy the newest pre-migrate copy over node-settings.json (settings changed
  # after the v8 migration are lost; re-apply them in the older UI)
  ```
  API keys live outside node settings in `naslos-keys` Secrets and are not
  exported; re-enter them after rolling forward.
- **`Apply failed with 1 conflict` on a Naslos upgrade**: the release was
  first installed by the desktop engine, whose server-side apply owns fields
  this release changes. The upgrader forces conflicts on `helm upgrade` and
  `helm rollback`; an older release without that flag must be upgraded to a
  build that has it. The Helm history description carries the full conflict
  list (`helm -n naslos history naslos --max 2`).
- **Authelia not ready after an upgrade**: its startup check fatals when
  `ldaps://` is not listening yet, which used to restart it with container
  backoff for one cycle while OpenLDAP initialised. The chart now renders a
  best-effort `wait-for-ldap` init container (UID 65534, no capabilities,
  read-only root) that probes `<openldap-service>:636` for up to ~2 min (30 attempts of a 2 s
  connect timeout plus a 2 s sleep; ~60 s when connects fail fast) before
  Authelia starts; it exits 0 on timeout so a genuinely-down directory never
  blocks the portal. If Authelia still restarts after that window, check the
  LDAP pod logs and the `naslos-openldap` Secret's `authelia-password` (a
  `LDAP Result Code 49` is a bind mismatch), not Helm. The upgrader allows ten
  minutes for the rollout before rolling back.
- **Talos A/B rollback**: Talos boots the previous slot automatically. Confirm
  with `talosctl -n <node> get version`; the operation reports `failed` with
  "rolled back". Fix the cause (image/schematic) before retrying.
- **Failed `upgrade-k8s`**: there is no automatic rollback. Check
  `kubectl get nodes -o wide` and
  `kubectl -n kube-system get pods`; re-run
  `talosctl upgrade-k8s --to <version>` (it is idempotent) or restore the etcd
  snapshot from `/var/lib/naslos/backups/etcd-<ts>.db` on the node if the
  control plane does not return. Keep the three newest snapshots.

## Account recovery (administrator lockout)

A lost password and a lost second factor (TOTP/WebAuthn) look the same from the
sign-in page. Both are recoverable with the installer **recovery ZIP** or an
admin `talosconfig`; neither needs a reinstall and neither reads application
records. Get the ZIP from wherever the installer saved it, or use an existing
admin `talosconfig`.

### 1. Get cluster access

1. Unzip the recovery ZIP on a workstation. It contains `kubeconfig`,
   `talosconfig`, the machine config and the Talos secrets bundle.
2. `export KUBECONFIG="$PWD/kubeconfig"` and check
   `kubectl -n naslos get pods`. If the kubeconfig is missing or expired,
   regenerate it from the Talos config:
   ```bash
   talosctl --talosconfig ./talosconfig -n <node> kubeconfig ./kubeconfig
   ```
   `<node>` is the node IP recorded in the ZIP's README/facts, not a public
   hostname.

### 2. Reset the password from the trusted path

The password route is owner-gated, not sign-in gated: a trusted pod that sends
the proxy secret and an admin group is enough. This is exactly the path the UI
uses, so it updates LDAP **and** the Samba NT hash (FR-IDN-09).

```bash
SECRET=$(kubectl -n naslos get secret naslos-proxy -o jsonpath='{.data.secret}' | base64 -d)
kubectl -n naslos-privileged exec deploy/naslos-terminal -- \
  curl -sS -X POST http://naslos-api.naslos.svc.cluster.local:8080/api/users/<uid>/password \
    -H "X-Naslos-Proxy-Secret: $SECRET" \
    -H 'Remote-User: <uid>' -H 'Remote-Groups: naslos_admins' \
    -H 'Content-Type: application/json' \
    -d '{"password":"<new-password>"}'
```

`<uid>` is the administrator's username. Diagnose a refusal by the response
shape, because the layers answer differently:

| Response | Meaning |
| --- | --- |
| Plain-text `401 Unauthorized` | The proxy gate refused the request: a stale/missing `X-Naslos-Proxy-Secret`, or the request came from a pod outside `TRAEFIK_CIDR`. This is not a uid problem. |
| `403` with the body `"Forbidden"` (a JSON string, not an object) | You authenticated but lack the `naslos_admins` group (`Remote-Groups`). |
| JSON object `{"error": ...}` | The handler ran: a uid that does not exist, a body-validation error, or LDAP being unavailable. |

On success, sign in at `https://<domain>/authelia` with the new
password; SMB converges within `shares.confCheckInterval`.

### 3. Remove a lost second factor

Deleting the device leaves the password unchanged and lets the next sign-in
start enrolment again. The Authelia container is distroless, so call the binary
directly (never a shell); the storage encryption key env is already in the pod.

```bash
# Lost authenticator app:
kubectl -n naslos exec naslos-authelia-0 -- authelia storage user totp delete <uid>
# Lost passkey / security key (all credentials):
kubectl -n naslos exec naslos-authelia-0 -- authelia storage user webauthn delete <uid> --all
```

Then sign in with the password and re-enrol TOTP or WebAuthn at
`https://<domain>/authelia/` (or the **Account** page's link).

### 4. If the API pod itself will not start

The password reset above needs a running API. If it is down:
1. `kubectl -n naslos rollout status deploy/naslos-api` and
   `kubectl -n naslos logs deploy/naslos-api` identify the cause (the common
   ones are an LDAP outage and a failed web upgrade; see "Manual recovery"
   above).
2. Restore the previous Helm revision (`helm rollback`), then repeat step 2.
3. Only if the control plane is gone: restore the newest etcd snapshot before
   touching applications (see the failed `upgrade-k8s` notes above).

The recovery ZIP also holds the Buddy Backup KEK warning: keep it safe, because
without `/var/lib/naslos/buddy-identity.json` the backups are unreadable.

## Network recovery

Settings → Network applies changes with a machine-side `--mode=try` guard
(60 s) and an API watchdog (5 min). If a change leaves the node unreachable and
both guards failed, recover the saved configuration instead of reinstalling:

1. **Read the saved snapshot.** It is the `pending.previousConfig` field in
   `NETWORK_STATE` (`/var/lib/naslos/network.json` on the `naslos-shares-config`
   PVC). With a running API pod:
   ```bash
   kubectl -n naslos exec deploy/naslos-api -- cat /var/lib/naslos/network.json
   ```
   If the API pod cannot start, mount the PVC in a debug pod and read the same
   file.
1a. **MCP state** lives beside it: `/var/lib/naslos/mcp.json` on the same PVC
   (`MCP_CONFIG`) holds the enabled flag and the token hashes. The same
   debug-pod read works when the API is down, and an operator-side
   `"enabled": false` edit is the emergency kill switch for the MCP endpoint
   when the UI is unreachable.
2. **Apply the snapshot from a workstation** that has the admin talosconfig:
   save the `previousConfig` string as `previous.yaml`, then
   ```bash
   talosctl apply-config --file previous.yaml --nodes <node> --mode=no-reboot
   ```
   `no-reboot` is deliberate: the snapshot restores the working link state
   immediately.
3. **Console / ISO fallback.** If the Talos API is also unreachable, boot the
   node's maintenance ISO or use the console and apply the same file with
   `talosctl apply-config`. Only after the node is reachable again should you
   diagnose from the UI.

The change record is a crash-recovery aid, not a backup: it holds one pending or
just-finished change. The install-time machine config remains in
`bootstrap/vm/controlplane.yaml` and the installer recovery ZIP.

## NetBird remote access: disconnect and rescue

Remote access is configured from the API or the admin-only guided UI at
`/remote-access` (also setup wizard step 7) and is admin-only and audited:

- **Connect:** `PUT /api/remote-access/netbird` with `{setupKey,
  managementUrl?}` (NetBird Cloud is the default; any self-hosted management
  URL must be an `https` origin and is SSRF-guarded unless
  `allowPrivateManagementUrl: true`). The one-off setup key is stored only in
  the `naslos-netbird-setup` Secret in `naslos-keys` until `wt0` appears, then
  the API replaces the `ExtensionServiceConfig` document without
  `NB_SETUP_KEY` and purges the Secret. Use a fresh limited-use key; reusing a
  consumed or deleted-peer key leaves the client waiting for login.
- **Disconnect:** `DELETE /api/remote-access/netbird` stops `ext-netbird` by
  deleting the `ExtensionServiceConfig` document (guarded, restored from a
  key-free snapshot if the patch fails), purges the Secret and persists the
  cleared settings before clearing pending state or observing the disabled
  transition. A purge or settings failure never restores a key-bearing
  document. If rollback fails, DELETE returns both errors and preserves a
  retryable recovery record (an existing record keeps its target, stage flags
  and attempt budget, which the failed rollback consumes); DELETE force-clears
  only a terminal `failed` record after surfacing the error, leaving retryable
  `Finalizing`/`Reverting` records for the watchdog, and is the escape hatch
  once a Failed record exists (the UI exposes **Clear cleanup** for any node
  with `cleanupFailed`, enabled or disabled, or a disabled node with
  `setupKeyPending`, and calls DELETE). It does **not** delete the peer on the NetBird management server —
  Naslos stores no NetBird API token (D8), so the peer stays listed offline
  until you remove it in the NetBird dashboard. A later Connect needs a fresh
  setup key. An FR-NET network change and a remote-access change
  cannot overlap; both return `409` while the other is pending, because both
  mutate the full machine config under one shared node-config lock.
- **Managed DNS (FR-NB-09):** with a managed DNS domain (`ovh` or `cloudflare`
  in the Domains store) and `wt0` connected, the API publishes
  `nas.<domain>` as an A record pointing at the node's NetBird IPv4 through
  the existing managed DNS provider, following FR-DNS-09 ownership/adoption
  (an existing matching A record is adopted and never deleted; any other
  record at the name is left alone and reported as an error). The record is
  updated when the NetBird IP changes and removed on disconnect, on
  `DELETE`, or when the domain is removed. No record is created while
  disconnected or without a managed domain; the latest state/error is in
  `GET /api/remote-access/netbird` `managementDns` (poll retries failures).
  Private apps (FR-NB-14) publish only `<subdomain>.<managed-domain>` as an A
  record to the same NetBird IP while remote access is enabled and connected
  with a managed domain; they never get a public CNAME, adopted records are
  never deleted, and disconnect/disable/level/domain changes remove the owned
  record (LAN access stays on the local name). The same reconcile hooks and
  poll cadence update Private app records and routes (FR-NB-16).
  Provider/credential changes delete the old owned records (managed and
  owned app/Private A records for that domain) with the old provider/Secret
  BEFORE overwriting the domain or credentials Secret (502 on failure),
  domain DELETE aborts 502 on cleanup failure, and out-of-band provider
  deletes/edits/conflicts are detected on a bounded re-verify cadence; config
  import runs the same cleanup-before-overwrite, a refresh failure keeps the
  new record identity/ownership, and a legacy unidentifiable provider mismatch
  releases the state instead of blocking DELETE.
- **Private and Local app exposure (FR-NB-13/14/15):** an app's
  `exposure.level` is `local` (LAN only, no public DNS record),
  `private` (LAN plus NetBird peers) or `public` (Internet, existing CNAME
  path). A Private route keeps the local hostname for LAN clients and adds
  `<subdomain>.<managed-domain>` with `ipAllowList.sourceRange` equal to the
  LAN CIDR(s) plus the NetBird CIDR(s); its A record points only at the
  connected NetBird IP. Private requires TLS; auth+TLS both off stays Local.
- **Dashboard routes (FR-NB-10):** the API renders `nas.<domain>` routes for
  the UI, API, Authelia portal and HTTP→HTTPS redirect, allowed by
  `ipAllowList.sourceRange` ONLY from the LAN CIDR(s)
  (`networkPolicy.ingressPluginsCIDR`) plus the NetBird CIDR(s)
  (`networkPolicy.netbirdCIDR`, default `100.64.0.0/10` — RFC 6598 CGNAT, not
  public, so it is safe and survives account range changes). The routes use
  the domain wildcard TLS Secret and the existing Authelia cookie/rule
  (`<domain>` / `*.<domain>`) which cover `nas.<domain>`. Traefik's
  NetworkPolicy (and optional host firewall) admits the NetBird range on 443
  (and 50000 for Talos API). `/api/metrics`, the Traefik dashboard
  (`/traefik`) and MCP (`/mcp`) are excluded from the remote host and stay on
  the primary host's existing routes. Authelia gets a `group:naslos_admins`
  `two_factor` rule ahead of every `one_factor` catch-all for every SSO
  domain (apex and `*.<domain>`), including promoted domains; the portal
  Service uses `AUTHELIA_NAMESPACE`. Raw-IP Authelia sync failures are
  retried and surfaced as `managementAutheliaError`.
- **Rescue:** with a managed domain, the API adds `nas.<domain>` to
  `machine.certSANs` (only when uncovered) so the Talos API mTLS verifies by
  name; the dashboard uses `https://nas.<domain>`. A node without a managed
  domain gets no public DNS name; the API still renders a raw-IP dashboard
  route (`Host(<node-netbird-ip>)`, NetBird CIDR allowlist only, default
  certificate) and the status reports `dashboardUrl`/`rescueDashboardUrl` as
  `https://<node-netbird-ip>`. The connected NetBird IP is wired into
  Authelia's runtime fragments as an exact-host session cookie and
  admin-two-factor/one-factor rules (no wildcard), so login works on the raw
  host; only the certificate warning is accepted. The Talos API at
  `<node-netbird-ip>:50000` remains the secondary rescue path. LAN access is
  unaffected in both cases.
- **Control-plane address pinning (FR-NB-12):** the Talos patch pins etcd
  `advertisedSubnets`/`listenSubnets` (on the `EtcdMemberConfig` document) and
  kubelet `nodeIP.validSubnets` to the LAN subnet, so the `wt0` overlay address
  is never advertised as an etcd peer URL; disconnecting NetBird does not force
  an etcd address re-pick. CertSAN, status, management DNS and routes all use
  the same selected managed domain; adding/removing/promoting/changing the
  domain after enrolment reconciles the guarded `machine.certSANs` list (with
  a previous-list revert snapshot; a pre-existing SAN is never claimed or
  removed, and the list is re-verified on a bounded cadence). All reconciles,
  domain changes/DELETE cleanup and watchdog/revert transitions are serialized
  under the reconcile→config lock order, and GET status is read-only.
- **If the management server or peer is unreachable:** remote access is not
  required for LAN administration. From the LAN, use the web UI or the Talos
  API to disconnect/reconnect; no reboot is needed because the extension
  service restarts on config apply/delete. Never read, edit or print
  `/var/lib/netbird/config.json` (it holds the peer private key): to change
  identity, disconnect and enrol with a fresh setup key.
- **Alerts:** while enabled, the API polls the status (`REMOTE_ACCESS_POLL_SECONDS`,
  default 10 s, clamp 2–300 s) and raises `remote_access_lost` when
  `ext-netbird`/`wt0` goes down and `remote_access_restored` when it returns;
  the guarded enrol watchdog runs every 2 s and reverts within the 45 s try
  window. Cleanup stages (replace, Secret purge, settings write) are persisted
  per stage so completed stages are never re-applied; failures retry with
  bounded exponential backoff (2 s doubling to 120 s, 8 attempts). On
  exhaustion the record enters terminal `failed`, emits
  `remote_access_cleanup_failed`, stops blocking FR-NET, and PUT returns `409`
  pointing at DELETE, which force-clears the record after surfacing any error.
  The 10–30 s settle window suppresses false lost/restored alerts across the
  post-enrolment replacement restart; its completion derives the alert
  baseline from the live observation atomically with completion, and a failed
  live read at the deadline keeps the existing baseline and emits no alert. The pending change snapshot
  lives in `REMOTE_ACCESS_STATE` (`/var/lib/naslos/remote-access.json`, mode
  `0600`, no key; a pre-existing `NB_SETUP_KEY` is stripped semantically before
  snapshotting; an unsanitizable snapshot is quarantined while cleanup still
  purges the Secret and restores settings). The key and key-bearing patch
  string are volatile-wiped in memory (drop guard + compiler fence), and the
  temporary patch file is zero-filled before unlink on success and on
  partial-write/error paths (wipe failures are logged); residual copies in the
  OS page cache/backing store, crash dumps or the node's
  `/var/lib/netbird/config.json` are outside the API's control and must not be
  inspected or copied.

## CPU metrics

The dashboard's **CPU** card shows the model, 1/5/15-minute load averages,
temperature, and one usage bar per logical core. The API derives per-core usage
from two `/proc/stat` samples (a bounded delta) and reads frequency from
`/proc/cpuinfo`. The collector runs every 5 s (`METRICS_INTERVAL_SECONDS`).

- **Temperature is `—` / "not exposed on this node"** when the node has no CPU
  hwmon (`coretemp`/`k10temp`/`zenpower`) or thermal zone. The Talos VM has no
  sensor; physical hardware normally does. An absent sensor is not an error.
- The package temperature is preferred from a CPU hwmon; a generic thermal zone
  is only a fallback.
- Per-core usage is a short delta (about 200 ms), not the since-boot average, so
  the bars move with current load.

## Per-user and per-group quotas

**Pools → \<pool\> → Datasets → Quotas** sets a storage limit for one directory
user or group on one dataset (FR-QUO). The pool page lists the dataset's current
per-id usage and quota, sets a new quota from a human size (`10G`, `512M`, or
bytes), and clears one.

- **Numeric ids only.** Talos and the agent have no NSS/LDAP name resolution,
  so quotas are stored and read by numeric POSIX id (`userquota@<uid>`,
  `groupquota@<gid>`, `zfs userspace`/`groupspace -Hp -n`). The API resolves the
  directory name you pick to its `uidNumber` (users, from `ou=people`) or to the
  node's stable per-name gid (groups) before it calls the agent, and maps ids
  back to names for display. No name ever reaches a `zfs` argv.
- **Refusals.** A quota cannot target root (`0`) or an id below `1000`, an
  unknown name, an id that is not a current directory identity, a zvol, or an
  empty/zero/fractional size. A group is a Naslos group (its gid is the same
  `group_gid` hash the extrausers group file uses), not a fluid LDAP `posixGroup`.
- **Stale ids.** If a user or group is deleted, its existing quota stays on the
  dataset and is shown with `known:false` and a `user:<id>`/`group:<id>` label.
  Clear it by numeric id (the Clear button uses the id, so it still works).
- **Scope.** A user/group quota limits that identity's usage of the dataset; it
  is independent of the dataset-level `quota` property (FR-STO-07). Clear a
  quota to stop limiting new writes; existing data is never deleted. Object-count
  quotas (`userobjquota`/`groupobjquota`) are not implemented (`[OPEN]`,
  FR-QUO-07).
- **Verify on the node** (from a privileged pod, never this workstation):
  `zfs userspace -Hp -n -o type,name,used,quota <dataset>` should show the id
  with the quota in bytes.

## UPS power management

The optional network NUT client watches an external UPS and shuts the node down
gracefully before the battery runs out (FR-UPS, [ups.md](ups.md)). It is off
until an admin enables it on the **UPS** settings panel and sets
`networkPolicy.upsCIDR` so the API pod may reach the UPS host on TCP 3493.

- **On battery / low battery / comms lost** each alert once per outage through
  every enabled channel; they re-arm only after utility power returns.
- **Shutdown policy:** either a battery-percent floor or a continuous
  on-battery duration. When reached, the node gracefully stops VMs, force-stops
  survivors after the bounded window, scales app workloads down, flushes host
  writes and powers off through Talos. It never exports a pool.
- **Power returns early:** if utility power comes back while the sequence is
  still stopping VMs, it is cancelled and the stopped VMs are restarted.
- **Egress resets on a web upgrade:** `networkPolicy.upsCIDR` is operator
  chart config, not an installer key, so keep it in the operator's profile to
  retain UPS egress across upgrades (see [deployment.md](deployment.md)).
- **Credentials** are write-only and live in the `naslos-ups-credentials`
  Secret; they are never in the settings JSON or the config export.

## Disk health

**Disks → Disk Health** (`/disks/health`) shows every whole disk with its SMART
health and, for pool members, the ZFS vdev state and read/write/cksum counters.
Health reads are read-only and standby-safe; the page refreshes every 60 s.

- **SMART unavailable / standby** is normal on virtio disks (the VM), USB
  bridges and some RAID controllers, and for a disk that was asleep when polled.
  The ZFS half remains visible; a health read never wakes a sleeping disk.
- **FAILED** or a vdev `FAULTED`/`OFFLINE`/`UNAVAIL`/`REMOVED` is an error
  notification (`disk_failure`). Replace the disk, then let the pool resilver.
- **Temperature above 55 °C** or **wear at/above 80 %** is a warning
  (`zfs_health`). Both thresholds are chart values
  (`diskHealth.temperatureWarningC`, `diskHealth.wearWarningPercent`).
- Alerts are transition-only: a persistent condition does not repeat every
  minute, and clearing it sends one recovery notice. A removed disk is cleared
  silently.
- The agent image bundles a pinned static `smartctl` and mounts the host `/sys`
  read-only. `SMARTCTL_BIN=""` (or `agent.smartctl.enabled=false`) disables
  SMART while keeping the ZFS page.

### Scheduled self-tests

Disk Health also runs SMART self-tests (FR-DHK-07): a **short** test weekly and
a **long** test monthly per disk, both editable in the "Scheduled self-tests"
card at the top of the page. The schedule, the enable switch and the two guards
are stored in the API-owned node settings, so they survive a web upgrade.

- **Guards.** By default a test does not start while any pool is scrubbing or
  resilvering (the `Skip during scrub/resilver` toggle can turn that off), and it
  never overlaps a test already running on the same disk. A disk in standby
  is skipped by default (`Skip disks in standby`); clear it only if you accept
  spinning a parked drive up.
- **Catch-up.** After downtime the scheduler runs a missed test once, not once
  per missed period, so a node that was off for a month does not burst a queue of
  tests.
- **Results.** Each row shows the last short and long result with its time, and a
  running test shows a progress marker. A completed failure is an error alert
  (`smart_selftest_failed`) sent once; a later passing test clears the latch.
- **Run now.** "Run short" / "Run long" start a test immediately (subject to the
  scrub/resilver guard). The device path is validated by the agent; the kind is
  fixed, so nothing the page sends can reach `smartctl` as a free-form argument.

Do not run a long self-test on a disk that holds the only copy of data during a
rebuild: the test competes for the device and the pool is already stressed.

If the page shows `SMART is unavailable on this node`, check the agent pod logs
for a smartctl error and confirm the image contains `/app/smartctl`. A real
SATA/NVMe disk should report a health status; a virtio disk will not.

## Changing a pool's vdev layout

The pool page (`/pools/<name>`) offers four topology changes beyond "Add
Drive". Each starts from the page header and states its consequences before it
runs; all of them are refused while a scrub or resilver is running.

### Expand a RAIDZ vdev by one disk

The node runs OpenZFS 2.4.4, which supports RAIDZ expansion:
`zpool attach <pool> <raidzN-M> <disk>` widens one top-level RAIDZ vdev.

- The disk is added **permanently**. `zpool detach` is refused for a RAIDZ
  expansion, so there is no way to shrink the vdev again. Take a backup first.
- The pool stays usable while data reflows in the background; this can take
  hours or days on a large pool. The pool page shows the `expand:` progress
  (`8.30% done`, rate, time remaining) parsed from `zpool status`.
- The API requires `confirm` equal to the disk path, and returns `409` while
  any expansion, scrub or resilver is in flight.
- Capacity grows only as the reflow completes; a nearly full pool can take
  longer.

### Hot spare — API auto-replace (ZED substitute)

`zpool add <pool> spare <disk>` adds a hot spare to the `spares` group and
`zpool remove <pool> <disk>` removes an idle one. The `siderolabs/zfs`
extension **ships the `zed` binary but no service starts it**: `talosctl ls
/usr/local/sbin` lists `zed`, yet only `ext-zfs-service` runs (its `zfs-service`
process just imports pools at boot and exports them at shutdown), and neither
`talosctl processes` nor `talosctl services` shows any ZED. Nothing consumes ZED
events, so the API health watcher is the substitute: on a pool that opted in it
consumes an `AVAIL` spare for a faulted leaf.

The opt-in is a user property on the pool root dataset, so it travels with the
pool:

| Value | Meaning |
| --- | --- |
| `on` | The watcher may auto-replace a `FAULTED`/`UNAVAIL`/`REMOVED` leaf with an `AVAIL` spare |
| `off` or absent | Manual replacement only (every pool created before this release) |

A pool created by this release is written `naslos:spare-autoreplace=on` at
create. Change it from the pool page toggle or with the API:

```bash
# read / set the per-pool opt-in (admin; the PUT is audited)
GET /api/volumes/zfs/<pool>/spare-autoreplace
PUT /api/volumes/zfs/<pool>/spare-autoreplace  {"enabled": true}
```

The watcher is deliberately conservative and acts only when **all** hold:

- the faulted leaf was seen in **two consecutive** checks (a blip on one poll
  does nothing, and a recovered disk resets the count);
- no scrub or resilver is running on the pool;
- the vdev has no prior activation latch (a persisted, versioned
  `spare-autoreplace.json` beside the other API state), so a vdev is acted on
  at most once — a failed `zpool replace` alerts once and is not retried;
- an `AVAIL` spare exists; when several do, the lowest vdev path is picked.

Each attempt sends one alert and writes one audit entry (`zfs.spare_autoreplace`).
If the pool has no opted-in spare, replace the failed disk by hand:

```bash
# in the agent pod, on the node
zpool status <pool>                     # note the FAULTED/REMOVED disk
zpool replace <pool> <failed-disk> <spare>
```

To confirm the state on a node: `talosctl get extensions` shows the `zfs`
extension (2.4.5 at Talos v1.15.0), `talosctl ls /usr/local/sbin` shows `zed`,
and
`talosctl processes` / `talosctl services` show only `ext-zfs-service` — no
`zed` process. Auto-replace is the API watcher's job, not ZED's. A spare marked
`INUSE` in `zpool status` is serving a failed disk and cannot be removed until
that disk is replaced.

### Special (metadata) vdev

`zpool add <pool> special mirror <d1> <d2>` moves metadata (and, with
`special_small_blocks`, small blocks) onto a dedicated mirrored vdev. Only a
mirror of exactly two disks is accepted; a single-disk special vdev would make
metadata a single point of failure.

- **On a RAIDZ pool a special vdev can never be removed, and losing it loses
  the whole pool.** If the data vdevs tolerate more than one failure (RAIDZ2/3)
  the API additionally requires `confirm` equal to the pool name, because the
  two-disk mirror tolerates fewer failures than the data.
- Set the block threshold per dataset with `special_small_blocks` (for example
  `32K`) when creating a dataset; `0`/`none` disables it.

### Separate log (SLOG / ZIL) vdev

`zpool add <pool> log <disk>` moves the ZFS Intent Log (the write cache for
synchronous writes) onto its own fast device; `zpool remove <pool> <log>`
removes a plain log device again. This is **not L2ARC** — L2ARC (`cache`) vdevs
are managed separately via `POST`/`DELETE /api/volumes/zfs/{pool}/cache` (as
well as at pool creation), and runtime ARC limits are controlled via
`GET`/`PUT /api/volumes/zfs/arc`.

- A pool has **exactly one** `logs` group; a second add is refused. Only a
  plain, unmirrored log disk can be removed from the page. A mirrored log is
  replaced member-by-member with `zpool replace`, never removed wholesale.
- **Losing the SLOG costs write performance, not data.** ZFS falls back to the
  pool's main vdevs if the log device fails; the pool page says this before the
  button. It still writes to the disk: the same whole-disk, ownership and
  mount guards as "Add Drive" apply, and the operation is refused while a RAIDZ
  expansion or a scrub/resilver runs.
- Removal is refused while a scan is in flight, and a device that is not a
  top-level `logs` member is refused, so this route can never pull out a data
  vdev.

## Troubleshooting

### Cannot log in via web

1. Check Authelia logs: `kubectl logs -n naslos statefulset/naslos-authelia`.
2. Verify `LDAP_HOST` and that the Authelia bind password comes from the
   `naslos-openldap` Secret key `service-password` via
   `AUTHELIA_AUTHENTICATION_BACKEND_LDAP_PASSWORD_FILE`; the `authelia-config`
   ConfigMap no longer holds it.
3. Test a bind directly:
   ```bash
   ldapwhoami -H ldaps://naslos-openldap:636 \
     -D "uid=user,ou=people,dc=naslos,dc=local" -W
   ```
4. Check TOTP/WebAuthn registration for 2FA users; check the regulation ban
   (`max_retries: 3`, 5 min ban).

### Cannot access SMB shares

1. Check the Samba logs
   (`kubectl -n naslos-privileged logs ds/naslos-samba`; file logs under
   `/var/log/samba/%m.log`).
2. Verify the account mirror reached the node: the agent writes
   `/var/lib/naslos/shares/smbusers` (read it with
   `talosctl -n <node> read /var/lib/naslos/shares/smbusers`) and the Samba
   entrypoint logs "resolve through NSS" for each account. `GET
   /api/shares/status` reports whether the rendered config was applied.
3. Test: `smbclient //naslos/share -U user`.
4. Ensure the share path exists under `/var/mnt` and the ZFS dataset is
   mounted (`zpool status`, `zfs list`).

### Password changes not taking effect

1. Check both stores:
   - LDAP: `ldapsearch … uid=<user> userPassword` (hash changed?)
   - Samba: the `smbusers` mirror on the node (above), or
     `kubectl -n naslos-privileged exec ds/naslos-samba -- pdbedit --list`
     (NT hash changed?)
2. Confirm the API reached the agent so the mirror was re-rendered: check the
   API/agent logs and
   `curl -s https://naslos.local/api/shares/status`; the agent must be
   reachable at `naslos-agent.naslos-privileged:9090`.
3. Look for render/apply errors in the API and agent logs.

### ZFS pool not imported after reboot

- Confirm the ZFS extension is installed: on the node,
  `ls /host/usr/local/sbin/zpool`.
- Check `zfs-service` ran: `zpool import -fal` output in node system logs.
- The agent imports with `zpool import -N`, remaps every stored mountpoint to
  `/var/mnt/<pool>/…`, and mounts deliberately. A forced import is never
  automatic: it needs `{force:true, confirm:"<pool>"}` on
  `POST /api/volumes/zfs/import`. If you must do it by hand on the node, keep
  `-N` and inspect `zfs get mountpoint` before mounting:
  ```bash
  zpool import -N -f <pool>
  zfs list -H -o name,mountpoint,canmount -r <pool>   # remap anything outside /var/mnt/<pool>
  zfs set context=none … <pool>
  ```

### Users/Groups page says "Identity/LDAP is not reachable"

The API connects to LDAP lazily and reconnects on demand, so this is
transient by design.

1. Check LDAP is actually up: `kubectl -n naslos get pods,svc naslos-openldap`
   and `kubectl -n naslos get endpoints naslos-openldap` (a Service with no
   endpoints means the pod is not ready).
2. Check what the API thinks: `curl -s localhost:8080/api/ready` (via a
   `kubectl port-forward`, or through the ingress with a session —
   `/api/ready` is behind the 2FA gate) → `{"status":"ok","ldap":"up"|"down"}`.
3. The error body names the underlying cause (e.g. `dial tcp …: connect:
   connection refused`, or `no such host`).
4. **No API restart is required** — the next request after LDAP returns will
   succeed. Restarting the API pod is only a last resort.
5. If `ldap: down` persists while LDAP is healthy, check the API's secret and
   CA: `LDAP_BIND_PASS_FILE` (Secret `naslos-openldap`/`service-password`, mounted at `/var/run/secrets/ldap-bind/service-password`) and
   `LDAP_CA_CERT` (Secret `naslos-openldap-tls`).
6. Startup ordering: on a cold start the API waits briefly (best-effort,
   ~10 s) for OpenLDAP, then starts anyway. `kubectl -n naslos logs
   deploy/naslos-api -c wait-for-ldap` shows whether the wait succeeded.

> Historical note: before the lazy client, a failed startup bind set the
> identity client to `nil` permanently, so this error stuck until the API pod
> was restarted by hand. That is fixed (spec FR-IDN-11/12).

### Agent unreachable

- Agent runs as a DaemonSet in `naslos-privileged`:
  `kubectl get daemonsets -n naslos-privileged`; confirm it is on the same host
  as the pool.
- API reaches the agent through the agent Service in that namespace
  (`naslos-agent.naslos-privileged.svc.cluster.local:9090`). NetworkPolicy is
  **enforced** (Cilium, AUDIT-M4), but the agent is `hostNetwork`, so pod-level
  policy does not cover `:9090` and the shared bearer token remains the control
  on that port (the open M4 residual). The agent's old ClusterRole was removed
  (AUDIT-M5) — it has no Kubernetes API permissions at all.

## App storage pools

New installs can put the chart's config/database PVCs on a ZFS pool. In the
install dialog choose **Storage pool**; the API creates a pool-scoped
local-path provisioner in `local-path-storage` and a
`naslos-pool-<slug>-<hash>` StorageClass, then points every
`persistence.*.storageClass` at it. The provisioned PVs land under
`/var/mnt/<pool>/apps`. Leave the selector on **Default (local-path)** for the
previous behaviour. The dataset selector is separate: it controls the app's
media/data claim, not its persistence PVCs.

## File broker (`naslos-files`, FR-FILE A1/A2/A3; FR-LINK B1; FR-RAG C2/C3)

The file broker, the `/api/files/*` API routes, the `/files` web UI,
download-only share links, extraction/indexing and search/Ask are implemented
and merged on `master` for the 0.9.0 release. `v0.9.0` was tagged/released and
`v0.9.2` is deployed on the production node (Helm revision 99, Talos v1.15.0,
Kubernetes v1.37.0); the 0.9.0/0.9.1 live feature drills remain pending. See
[files.md](files.md) for the full architecture, API
and failure semantics and [search.md](search.md) for model connections and
search.

- Pod: `deploy/naslos-files` in `naslos-privileged` (pod-network, never
  `hostNetwork`), Service `naslos-files:9092`, root with minimum caps and a
  read-only rootfs, `/var/mnt` RW `HostToContainer`.
- Readiness: `curl -sk https://naslos-files.naslos-privileged.svc.cluster.local:9092/ready`
  from a trusted pod; health is `/health`.
- Identity comes from OpenLDAP through the workload-namespace copy
  `naslos-files-ldap` (read-only `authelia-password` + `ca.crt`, rendered from
  `naslos-openldap`/`api.ldapCA`) over the cross-namespace FQDN
  `naslos-openldap.<release-ns>.svc.cluster.local`; the OpenLDAP
  certificate SAN includes that FQDN (rotate `naslos-openldap-tls` before
  upgrading from a chart whose cert lacked it). If LDAP is down the
  broker fails identity requests closed (503) and does not serve stale cache.
- Dataset maintenance (lock, rollback, destroy including forced unmount,
  promote, pool destroy/export) calls the broker quiesce hook first and fails
  with 503 if the configured broker cannot be reached; unlock calls resume for
  deferred cleanup. There is no new Helm toggle for this.
- `.naslos/` appears over NFS and inside snapshots, replication and backups;
  it is hidden in the browser and vetoed in Samba. Never delete it manually on
  a live dataset; if the immutable flag is unavailable ownership is checked on
  open and a bad folder is rebuilt.
- 0.9.0 release: make the `ghcr.io/aessemops/naslos-files` GHCR package public
  before deploying, like the other chart images.

## AI model connections (FR-RAG C1)

Settings → **Model connections** (admin-only, both Easy and Advanced) manages
OpenAI-compatible embeddings/answer providers. Naslos runs no model runtime on
the NAS: an operator supplies cloud API keys or points at a local Ollama or
other OpenAI-compatible server (LAN `nodeCIDR` or an app-namespace Service,
with the explicit private-network opt-in). API keys are write-only in
`naslos-keys` Secrets (`naslos-ai-*`); they never appear in API responses, logs,
audit records or config exports. The chart always renders
`naslos-api-ai-egress` and the API enforces the connect-time policy (see
[search.md](search.md)).

### Per-dataset extraction and index (FR-RAG C2)

The same page's **Dataset indexing** section configures each dataset: enable,
embedding connection/model, optional answer connection/model, OCR languages
(English default; English, Ukrainian, French, German, Spanish, Italian,
Portuguese, Polish, Dutch shipped), excluded folders, max file size and
optional monthly token cap. Dry scan shows file count/size/estimated tokens
before enabling (never a price) and encrypted datasets show the extra
warning. Cloud providers require explicit provider+dataset consent (audited as
`ai.index.consent`; changing provider asks again); disabling offers to delete
the index; read-only datasets are refused.

- Indexes live at `<dataset>/.naslos/index/index.sqlite` (SQLite FTS5 +
  `sqlite-vec` 0.1.9). They are always rebuildable from files; delete the
  index at any time from the UI or `DELETE /api/ai/datasets/{id}/index`.
- A corrupt index is moved aside (`index.sqlite.corrupt-*`) and rebuilt; search
  stays unavailable until the rebuild finishes. Changing the embedding model
  builds a new index alongside the old one and swaps when ready.
- The broker walks one dataset (not child datasets) and sends bytes over a
  Unix socket to the unprivileged **extractor sidecar** in the `naslos-files`
  pod (same image; no data mounts, non-root, dropped capabilities, CPU/memory
  limits, size/page/pixel/decompression/time/output guards). A bad file is
  recorded with a reason and never stops the job.
- Indexing runs one dataset at a time with bounded batches, low priority,
  hourly rescans plus immediate browser-change rescans, pauses during pool
  scrub/resilver or low pool free space, pauses with provider backoff/alert on
  provider errors, and stops at the monthly token cap or the chunk cap
  (`min(100000, floor(38400000 / dimension))`; at the cap name/keyword search
  stays available with a UI warning). Provider state and pending chunks
  resume after restart.
- Quiesce for lock/unmount/rollback/destroy closes every index handle and
  blocks index operations until resume; resume reports `rebuildQueued` when a
  rebuild is deferred.
- Checks: `rust/files/src/index/` and `extract/` tests, `rust/api/src/server/rag.rs`
  and `rag.rs` tests, `node_settings` v8→v9 migration tests,
  `ui/tests/ai-indexing.spec.ts`, `ui/tests/files.spec.ts`, and
  `scripts/audit.sh` (`check_files_extractor_tooling` + sidecar chart checks).
- Search and cited Ask (C3) are implemented: `/api/search` and
  `/api/search/ask`, per-hit worker permission re-checks, per-dataset RRF,
  keyword fallback/notices, rate limits and metadata-only question audit; see
  [search.md](search.md) and [files.md](files.md).

## Privileged workloads and why (AUDIT-L3)

There are two namespaces, separated by AUDIT-M6: the hostNetwork/privileged
workloads (agent, samba, nfs, terminal) live in **`naslos-privileged`**, while
`naslos` holds the authenticated services. `naslos` still enforces PSA
`privileged` **by necessity** because the API mounts hostPath volumes, which
`baseline` forbids. Each privileged workload, and the reason it cannot be less:

| Workload | Privilege | Why |
|---|---|---|
| `naslos-agent` (DaemonSet) | `hostNetwork`, `privileged`, hostPaths `/`, `/dev`, `/run`, `/var` | runs `zpool`/`zfs` against the node's pools and `chroot /host` for the extrausers/smb.conf mirrors; `/dev` and `/run` carry the ZFS and udev state |
| `naslos-samba` (DaemonSet) | `hostNetwork`, `CHOWN`/`DAC_OVERRIDE`/`FOWNER`/`FSETID`/`SETGID`/`SETUID`, hostPaths share-config/extrausers/datasets | SMB must bind 445 on the node and chown files it creates inside the datasets it serves |
| `naslos-nfs` (DaemonSet) | `hostNetwork`, same capability set, hostPaths share-config/datasets | NFS must bind 2049 and hand out the datasets' real UIDs |
| `naslos-terminal` (Deployment) | `privileged`, hostPaths `/`, `/var/mnt`, `/dev` | the operator's root shell inside `chroot /host`; gated by the API's owner auth (proxy secret + admin) and it never listens on a port itself |
| `naslos-files` (Deployment) | root with minimum caps (`CHOWN`/`DAC_OVERRIDE`/`FOWNER`/`KILL`/`LINUX_IMMUTABLE`/`SETGID`/`SETPCAP`/`SETUID`, read-only rootfs), hostPath `/var/mnt` RW `HostToContainer` | serves user paths as per-identity worker processes after dropping uid/gid/groups and capabilities, owns `.naslos/` state, and needs `CAP_LINUX_IMMUTABLE` for its immutable flag; pod-network only, ingress from the API pod, no Internet egress; the same image's extractor sidecar runs non-root with no data mounts |
| `naslos-traefik` | `hostPort` 80/443 | it is the LAN entry point, so it binds the node's ports directly |

Everything else — `naslos-ui` and `naslos-authelia` — runs non-root with
capabilities dropped and needs no hostPath. `naslos-api` runs non-root too, but
mounts hostPath volumes for the shares view and the fixed read-write pools mount
(`buddy.poolsHostPath` → `/pools`) that Buddy receive writes into; it chowns the
chosen dataset root through the agent rather than an init container. That hostPath
is why its namespace must stay `privileged`. The pod carries
`supplementalGroups: [10000]` so it can traverse `10001:10000` mode-2770 share
datasets; the read-write pools mount inherits that group, so the API process can
write every share dataset even though its code only writes under the selected
receive dataset. That residual is documented in
[buddy-backup.md](buddy-backup.md) (owner decision). Any future
change that adds a privileged workload should add it to this table in the same
change.

## UI test modes

The Playwright suite has two modes:

- **Live, authenticated** (`npx playwright test`): the `setup` project logs into
  Authelia and the `chromium` project runs the specs against `PLAYWRIGHT_BASE_URL`
  (the production node by default). This mutates the node, so run it in a
  maintenance window; the credentials file and `NASLOS_RECEIVER_URL` are
  documented in [deployment.md](deployment.md).
- **Mocked, local** (`npm run test:mocked`): builds the UI, starts
  `vite preview` on port 4173 and runs the `mocked` project with an empty
  `storageState`. The specs answer every `/api/` path with `page.route`, so no
  node, Authelia session or live fixture is needed. The project's `baseURL`
  comes from `PLAYWRIGHT_BASE_URL` and defaults to `http://localhost:4173`.
  `tests/cloud-backup.spec.ts` runs only in this mode; the live `chromium`
  project ignores it, and the mocked project skips when `PLAYWRIGHT_BASE_URL` is
  not a local URL or the preview is not running, so a bare `npx playwright test`
  still runs the live suite. `tests/session.spec.ts` (the Authelia expiry
  redirect, FR-IDN-18) also runs only in the mocked project.

## Reference

- [archive: architecture](architecture.md) for trust boundaries.
- [identity-sso.md](identity-sso.md) for the password path and header trust.

## Credential rotation after upgrading from 0.2.2 or earlier

Installers up to 0.2.2 passed the first administrator password and the
`naslos-proxy` shared secret as arguments of a `pods/exec` call. Talos writes
the kube-apiserver audit log at `level: Metadata`
(`bootstrap/vm/controlplane.yaml`, and the installer's generated config), and
that level records the request URI — which contains the `exec` command and its
arguments. Talos retains the audit log for 30 days.

The engine no longer does this (0.2.3): admin creation sends the values on
`curl`'s stdin and the password comes from stdin/env. Existing nodes still hold
the old values in `/var/log/audit/kube/kube-apiserver.log`, so treat both as
disclosed and rotate them after upgrading.

### Administrator password

1. Sign in to the UI as the administrator and change the password under
   **Users**.
2. If the node was exposed, also remove the TOTP device and re-enrol it:
   `kubectl -n naslos exec -it naslos-authelia-0 -- authelia storage user totp delete <uid>`
   then generate a new one (the UI/CLI prints a new otpauth URI).
3. Confirm the old password fails at the Authelia portal, then sign in again.

### Proxy shared secret

The secret is the `secret` key of the `naslos-proxy` Secret (or the Secret named
by `auth.proxySecretName`). It is consumed by Traefik's `proxy-identity`
middleware and by the API as `PROXY_SHARED_SECRET`.

1. Generate a new value, e.g. `openssl rand -base64 48`.
2. Prefer a Secret you manage out of band:
   `kubectl -n naslos create secret generic naslos-proxy --from-literal=secret="$NEW" --dry-run=client -o yaml | kubectl apply -f -`
3. Restart both consumers so they pick up the new value:
   `kubectl -n naslos rollout restart deploy/naslos-api deploy/naslos-traefik`
   (an in-place `helm upgrade` with `--set auth.proxySecret="$NEW"` also works;
   the chart reuses the existing Secret on upgrade only when the value is not
   set).
4. Expect a short forwardAuth outage while the pods roll. Verify with
   `kubectl -n naslos rollout status deploy/naslos-api`, then
   `curl -sk https://<domain>/api/health` through the proxy and one login.

Do not commit either value. The audit log is retained by Talos and cannot be
rewritten through the API; rotation is what removes its value.
