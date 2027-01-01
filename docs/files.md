# File browser, share links and per-dataset search (`FR-FILE`)

Status: **A1 broker, A2 file API, A3 `/files` UI, B1 share links, C2
extraction/index and C3 search/cited Ask are implemented.**

A0 proved the security primitives and SQLite/RAG costs on a scratch VM
([file-browser-rag-spike.md](file-browser-rag-spike.md)); the requirements are
`FR-FILE` in [spec.md](spec.md) §3.21–§3.23. This document describes the
broker, its API routes and deployment. The browser UI (A3) is implemented
against the `/api/files/*` and `/api/share-links/*` contracts; share links are
implemented (B1, FR-LINK); per-dataset extraction/index storage (C2) and the
public search/cited Ask endpoints (C3) are implemented.

## Architecture

```
browser ─▶ naslos-api (naslos)
                │  HTTPS + bearer token, CA pinned (FILES_TOKEN/FILES_CA_FILE)
                ▼
        naslos-files (naslos-privileged, pod-network Service :9092, never hostNetwork)
          │ root broker, minimal caps, read-only rootfs, /var/mnt RW HostToContainer
          ├─ identity resolver ──▶ OpenLDAP :636 (per request, cache ≤60 s)
          ├─ one worker process per identity (uid/gid/groups dropped, caps zero, NNP=1)
          ├─ openat2 relative to dataset root GUID (BENEATH|NO_SYMLINKS|NO_MAGICLINKS|NO_XDEV)
          ├─ SQLite/FTS5/sqlite-vec index in <dataset>/.naslos/index/ (root, reached via the broker only)
          └─ unprivileged extractor sidecar (same image, Unix socket, no data mounts)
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

### Broker endpoints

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
| `POST /api/v1/files/list` `/stat` `/mkdir` `/rename` `/move` `/copy` `/delete` | descriptor-relative file operations for one user |
| `GET /api/v1/files/download` `/preview` | streamed file/folder ZIP64 download and safe preview (`Range`, `ETag`, CSP); `download`/`preview` accept optional `expectedInode`/`expectedDevice` for the share-link binding (a replaced entry fails as not found), and `stat`/`list` responses include `device`/`inode` |
| `POST /api/v1/files/trash/list` `/restore` `/empty` `/purge` | per-user trash and the daily >30-day purge |
| `POST /api/v1/files/upload/begin`, `PUT .../{id}/chunk`, `POST .../{id}/commit`, `DELETE .../{id}` | resumable upload sessions and stale-part sweep |
| `GET /api/v1/files/jobs`, `GET/DELETE /api/v1/files/jobs/{id}` | cross-dataset move/copy job status and cancellation |
| `POST /api/v1/index/dry-scan` | count files/bytes/estimated tokens, excludes and size limits (never writes `.naslos/` or a price) |
| `POST /api/v1/index/sync` | one bounded dataset scan pass: change detection, extractor calls, chunk storage, deletions, chunk cap |
| `POST /api/v1/index/pending` `/vectors` | read unembedded chunks / accept vectors + token usage from the API (the broker never sees an API key) |
| `POST /api/v1/index/status` `/search` | per-dataset status/fallback flags; `/search` requires `uid`, runs keyword/name + vector search (store deduplicates paths before its unique-file limit), fuses them with reciprocal rank fusion **per dataset**, re-opens every candidate hit in that user's worker (`checkRead`), aligns paging with the public caps (offset 0–400, page 1–500, candidate ceiling 2000) and returns a paginated, permission-filtered page with explicit raw-candidate exhaustion (`hasMore` only; never a hidden-hit count) |
| `POST /api/v1/index/delete` | delete this dataset's index files (never user files) |
| `POST /api/v1/index/build/start` `/swap` `/discard` | build a new index alongside the current one for an embedding-model change, then swap or discard |

The public `/api/files/*` routes (FR-FILE-08) are in `naslos-api`, declared at
the signed-in baseline tier in `rust/api/src/rbac.rs`, and refuse MCP tokens
because those have no POSIX identity. The API resolves the public dataset GUID
from the agent's authoritative dataset list and passes the dataset name plus
the caller's uid to the broker; the broker resolves identity from LDAP on every
request and runs the operation in that user's worker.

### Public file API (A2, FR-FILE-08)

| Route | Methods | Behavior |
| --- | --- | --- |
| `/api/files/roots` | GET | Visible readable roots as a JSON array: `{dataset: guid, name, datasetName, locked, writable, indexingEnabled, askAvailable, askConsentRequired, askUnavailableReason}`; when indexing is configured the entry also carries `scope: "cloud"\|"local"` (FR-RAG-05 badge data). `askAvailable` requires indexing enabled + enabled answer connection/model + matching cloud answer consent (FR-RAG-18); otherwise `askUnavailableReason` explains why (`consent_required`, `indexing_disabled`, `no_answer_model`, `answer_provider_unavailable`) and `askConsentRequired` flags the consent case |
| `/api/files/list` | GET | `?dataset=<guid>&path=&offset=&limit=` → `{entries, total, offset, limit}`; paged listing (limit clamped 1..=1000) |
| `/api/files/stat` | GET | `?dataset=<guid>&path=` → one entry `{name, path, kind, size, mtime, mime?, previewable?, target?, etag?}` |
| `/api/files/download` | GET | Streams a file with single-range `Range`, `206`/`416`, `ETag`/`If-None-Match`/`If-Range`, or a folder as a streamed ZIP64 (no disk staging) |
| `/api/files/preview` | GET | Inline only raster images, audio, video, PDF, and text as `text/plain; charset=utf-8`; HTML/SVG/unknown download as `application/octet-stream` with `Content-Disposition: attachment` |
| `/api/files/mkdir` `/rename` | POST | `{dataset, path, name}`; no-replace rename, `.naslos`/`.zfs`/`/` refused |
| `/api/files/move` `/copy` | POST | `{dataset, path, to: {dataset, path}}`; same-dataset move is one `renameat2(RENAME_NOREPLACE)`, same-dataset copy is synchronous, cross-dataset operations return `202 {jobId}` |
| `/api/files/delete` | POST | `{dataset, path}` moves into `.naslos/trash/<uid>/<id>.entry` with `<id>.json` recording the original path; rename refusal is an error, never permanent delete |
| `/api/files/trash` | GET | Merged array of the caller's trash entries across visible unlocked datasets (`dataset` is the public GUID) |
| `/api/files/trash/restore` | POST | `{dataset, id}` renames the entry back without replacing; `409` if the original folder or name is gone/exists |
| `/api/files/trash/empty` | POST | `{}` (all visible datasets) or `{dataset}` empties the caller's trash |
| `/api/files/upload/begin` | POST | `{dataset, path, name, size, overwrite?, sessionId?}` → `{sessionId, offset, chunkSize, size}` |
| `/api/files/upload/{sessionId}/chunk` | PUT | `?offset=` + `application/octet-stream` (≤ 8 MiB); explicit offset must equal the server offset |
| `/api/files/upload/{sessionId}/commit` | POST | `{overwrite?}` fsyncs and renames; `409` when the destination exists without `overwrite: true` |
| `/api/files/upload/{sessionId}` | DELETE | Cancels the session and removes its `.part` (or defers cleanup if the dataset is quiesced) |
| `/api/files/jobs` | GET | Caller's move/copy jobs |
| `/api/files/jobs/{id}` | GET, DELETE | Job `{id, kind, state, progress?, error?}` / cancel a running job |

#### Downloads and preview safety (FR-FILE-09/14)

- File downloads stream through the worker with 64 KiB frames (backpressure
  comes from the pipe); single `bytes=` ranges, suffix ranges, `ETag` from
  device/inode/size/mtime, `If-None-Match` (`304`) and `If-Range` are handled.
  A folder is streamed as a ZIP64 archive (stored entries, data descriptors and
  ZIP64 central directory/end records) with no temporary archive on disk.
  Unreadable files, symlinks, nested datasets and non-UTF-8 names are skipped
  and listed in `NASLOS-MANIFEST.txt` inside the archive.
- Preview classifies by extension on the server: raster images, audio, video,
  PDF and text (`text/plain`) are inline; HTML/XHTML/SVG/XML/scripts and
  unknown/binary types always download. Every file response carries
  `X-Content-Type-Options: nosniff` and
  `Content-Security-Policy: default-src 'none'; sandbox`; the API re-applies
  both headers when it proxies the stream.

#### Uploads (FR-FILE-10/11)

- A session is identified by a random id; `begin` with that `sessionId`
  resumes at the actual size of the hidden `.naslos-upload-<id>.part` file in
  the destination folder, so sessions survive a page reload (and broker
  restarts while the part exists).
- The part is created as the user with mode `0660` and worker umask `0007`, so
  setgid, default POSIX ACLs and ZFS quotas apply exactly as over SMB.
- Chunks are ≤ 8 MiB; `offset` must equal the current part size (`409`
  otherwise). Write failures (`ENOSPC`/`EDQUOT` and other I/O errors) remove the
  partial file and leave any destination untouched; the API returns `507` for
  space/quota failures.
- `commit` fsyncs the part, renames without replacing (`RENAME_NOREPLACE`)
  unless `overwrite` is explicitly confirmed, fsyncs the directory, and removes
  the session. A successful commit replaces atomically; a failure leaves the
  original and removes the partial except for the `409` exists case (the part
  stays so the user can retry with overwrite confirmation).
- Stale sessions/parts older than 24 h are swept on upload activity and by the
  API's daily purge call. The API audit middleware records `begin`, `commit`
  and cancel (DELETE `files.upload`) and deliberately skips the chunk route —
  the only file route with a binary body exemption (the FR-VMT image upload
  exemption is unchanged).

#### Trash, moves/copies and jobs (FR-FILE-12/13)

- Delete requires the broker root to ensure `.naslos/trash/<uid>/` (owned by
  the user, `0700`), then the worker renames the entry into it and writes a
  metadata JSON file. If the rename fails (permissions, EXDEV, immutable,
  etc.) the error is returned and the source remains; there is no permanent
  delete fallback.
- Restore renames back with no-replace; emptying removes the user's trash
  entries. A daily task (API `run_trash_purge_loop`, broker
  `POST /api/v1/files/trash/purge`, and the broker resume hook) removes items
  older than 30 days by metadata mtime.
- Cross-dataset moves/copies run as cancellable jobs: a hidden
  `.naslos-copy-<jobId>` staging entry is created in the destination folder,
  every regular file is copied and verified by re-reading and comparing
  SHA-256, then the staging entry is renamed to the destination name without
  replace. A move removes the source tree only after that verification; a copy
  never modifies the source. Cancellation kills the worker, cleans the staging
  entry (or defers it across a quiesce), and marks the job `cancelled`.
  Same-dataset moves are a single rename and never create a job.

#### Failure semantics (FR-FILE-17)

- Broker down/misconfigured/unreachable: file routes return
  `503 {"error":"files service is unavailable: …"}`; SMB/NFS, ZFS and the rest
  of the API are unaffected. `files_client` is the only consumer of the broker.
- LDAP down or identity refusal: the broker fails closed (`503`/`403`) and the
  API propagates the clear error; no stale broker-side identity is used.
- Audit unavailable: the generic middleware refuses every file mutation
  (`503 {"error":"audit unavailable: …"}`) before the handler runs; the chunk
  route is not audited, so begin is the fail-closed gate for an upload.
- Dataset locked/quiesced mid-transfer: quiesce cancels jobs, ends workers,
  interrupts upload sessions with a `409` explaining the dataset is quiesced,
  and defers `.part`/staging cleanup to `resume` after unlock. The API also
  rejects operations on locked/unknown datasets with a clear `409` before
  forwarding.
- Full pool/quota: upload chunks fail with `507`, the partial `.part` is
  removed, and an existing destination file is untouched.

#### Visibility and authentication

- The API resolves the public dataset GUID (`agent::Dataset.guid`) to the
  dataset name and applies the static hidden/locked rules (Buddy receive,
  `<pool>/vms`, `<pool>/apps`, pool roots not targeted by a share, `.zfs`,
  locked/unknown keystatus) before calling the broker; the broker enforces the
  same rules in `/api/v1/datasets/visible` and in the worker open.
- All file routes are `Baseline` in `rust/api/src/rbac.rs` (signed-in users,
  including read-only/operator groups). MCP tokens (`mcp:*`) are refused with
  `403` by the handlers because they have no POSIX identity.

## Per-dataset extraction and index (C2, FR-RAG-05…15/21)

- **Admin API/UI.** `GET /api/ai/datasets`, `PUT /api/ai/datasets/{id}`,
  `POST /api/ai/datasets/{id}/dry-scan`, `POST /api/ai/datasets/{id}/rescan`
  and `DELETE /api/ai/datasets/{id}/index` are admin-only and audited (see
  [search.md](search.md) and [api.md](api.md)). Settings live in
  `node-settings.json` schema v9 (`ai.datasets[]`). A read-only dataset is
  refused (`409`), cloud connections require an explicit provider+dataset
  consent recorded as `ai.index.consent`, and encrypted datasets carry the
  "text leaves the encrypted boundary" warning. The UI is on the existing
  Settings → Model connections page (admin navigation/sidebar unchanged); the
  `/files` header shows the selected dataset's Cloud/Local badge.
- **Storage.** `<dataset>/.naslos/index/index.sqlite` is created through the
  existing `.naslos` helper (owner-verified, immutable folder); one SQLite
  database per dataset holds `files`, `chunks`, FTS5 tables and a `vec0` vector
  table backed by **sqlite-vec 0.1.9** (the stable release, never the alpha
  0.1.10), all behind the `VectorStore` trait. The database is always
  rebuildable from files. A corrupt database is moved aside
  (`index.sqlite.corrupt-*`) and a fresh index is created with
  `needsRebuild`; keyword/semantic search reports unavailable until the next
  complete sync. The embedding-model change flow creates
  `build-<id>.sqlite` alongside the current index and swaps only when complete;
  a provider failure or `discard` leaves the old index searchable (keyword
  fallback).
- **Change detection and load control.** A walk compares inode, size, mtime
  and ctime, then a SHA-256 content hash, so unchanged files and
  metadata-only changes do not re-embed; deleted files are removed from the
  index. The walk uses `openat2` confinement, skips `.naslos`/`.zfs`, symlinks
  and nested datasets (one dataset, never children), and respects excluded
  folders and max file size. Indexing runs one dataset at a time with bounded
  batches, low thread priority, hourly rescans + immediate browser-change
  triggers, pauses during pool scrub/resilver or low pool free space, pauses
  with exponential provider backoff + alert on provider errors, stops at the
  monthly token cap or chunk cap, and resumes unfinished files/pending chunks
  after restart. Unchanged failed files wait for a retry backoff
  (`RAG_FAILED_RETRY_BACKOFF_SECS`, default 300 s) and share a separate bounded
  per-pass retry budget, so many bad files cannot consume the changed-file
  batch or make a pass grow quadratically.
- **Chunk cap.** `max_chunks = min(100_000, floor(38_400_000 / dimension))`
  (100k@384, 50k@768, 25k@1536). At the cap embeddings stop and newly seen
  files remain name-only; name/keyword search stays available and the admin
  status/UI shows the cap warning.
- **Extractor sidecar (FR-FILE-16).** The same `naslos-files` image runs a
  second container (`--extract-server`) sharing only an emptyDir Unix socket
  (`EXTRACTOR_SOCKET=/run/naslos-extract/extract.sock`) and a small scratch
  emptyDir; it has **no** `/var/mnt`/data mount, runs as uid 65532 non-root
  with read-only rootfs, `drop: [ALL]`, seccomp `RuntimeDefault`, and CPU/
  memory limits. Bytes are sent over the socket as a length-prefixed frame;
  the sidecar enforces size, PDF pages, image pixels, ZIP decompression ratio,
  time and output limits. Formats: text, Markdown, code, CSV, HTML, PDF
  (`pdftotext` text layer, `pdftoppm`+Tesseract OCR fallback), DOCX/XLSX/PPTX,
  ODT/ODS/ODP, EPUB, images (Tesseract); all others name-only. OCR languages
  shipped: eng (default), ukr, fra, deu, spa, ita, por, pol, nld. One bad file
  is recorded with a reason and the job continues.
- **Embeddings.** The API requests embeddings with its own key custody and
  posts only chunk ids + float vectors + token estimates back to the broker;
  keys never reach the root broker pod. A chunk text never appears in the
  vector request. Provider failures pause with a reason, backoff and alert
  while keyword search continues.
- **Quiesce (FR-FILE-07).** `POST /api/v1/quiesce` now also closes every open
  SQLite index handle for the dataset (current and model-change build
  handles), blocks index operations (409), and marks an interrupted job so
  `POST /api/v1/resume` reports `rebuildQueued: true` and deferred cleanup
  runs after unlock. This prevents an open SQLite connection from surviving a
  ZFS rollback/snapshot split-brain (A0 spike).
- **Tests.** `rust/files/src/index/store.rs`, `index/scan.rs` (change
  detection, corrupt rebuild, quiesce close, chunk cap, model swap, read-only
  refusal), `rust/files/src/extract/mod.rs` (formats, OCR languages, guards,
  bad file, Unix socket), `rust/api/src/rag.rs`, `rust/api/src/server/rag.rs`,
  `ui/tests/ai-indexing.spec.ts`, `ui/tests/files.spec.ts`, and the rendered
  chart/tooling assertions in `scripts/audit.sh`.


## Public search and cited Ask (C3, FR-RAG-16…21)

- **Routes.** `POST /api/search` (one dataset or all readable datasets) and
  `POST /api/search/ask` (one dataset, SSE answer) are signed-in baseline in
  `rust/api/src/rbac.rs`, refuse MCP tokens (`403`), and are documented with
  their request/response/SSE shapes in [api.md](api.md#search-and-cited-ask-fr-rag-1621-c3)
  and [search.md](search.md#c3-status-search-permissions-and-cited-ask).
- **Permission check per hit (FR-RAG-17).** The index is built as root, so the
  broker's `/api/v1/index/search` requires the requesting `uid`, resolves the
  identity (disabled accounts refused, LDAP failure fail-closed), and opens
  **every** candidate path in that user's worker via `WorkerOp::CheckRead`
  (`openat2` `BENEATH|NO_SYMLINKS|NO_MAGICLINKS|NO_XDEV`, regular file only)
  before its name, snippet or count is returned. Unreadable, vanished, escaped,
  symlinked and nested-dataset paths are skipped; the handler keeps fetching
  larger candidate sets (up to 2000) until the page is full or candidates are
  exhausted. `hasMore` reports only whether more permitted hits exist; no total
  or hidden-hit count is returned. ACL and supplementary-group changes take
  effect on the next request without re-indexing (identity cache ≤60 s, new
  groups get a new worker identity).
- **All-readable scope.** The API asks `/api/v1/datasets/visible` for the roots
  the user's worker can open (admins get the same probe; locked/inaccessible
  roots skipped), searches each with its own model/settings, and interleaves
  the per-dataset RRF rankings rather than comparing vectors from different
  models.
- **Ask.** Retrieves at most 5 permission-checked hits, builds citations from
  those hits only, and streams the configured answer model's response as SSE
  (`meta`, `delta`, `done`, `error`) with no tools and untrusted-data prompt
  instructions. Prior turns are browser-only and clamped client-side. No answer
  model -> `409`; cloud answer providers require matching FR-RAG-06 consent
  (`409 consent_required` otherwise; `answerCloudConsent` / migrated `consentRequired` + `askUnavailableReason` reflect it); hidden files
  never reach the model or citations. Provider/key errors are generic and never
  include secrets or provider bodies. The retrieval query is clamped to the
  broker's 1024-char limit; all-readable search caches one query embedding per
  `(connection, model, dimension)`; cloud embedding connections also require
  matching consent before the provider call.
- **Tests.** `rust/files/src/index/scan.rs::rrf_tests::*`,
  `rust/files/src/server/index_handlers.rs::tests::*` (direct ACL change,
  disabled user, group change without reindex, nested path/symlink/odd names,
  hidden-hit pagination, chunk-deduped candidate expansion, aligned paging
  limits; `check_readable` in `rust/files/src/fsops.rs`),
  `rust/api/src/search.rs::tests::*`,
  `rust/api/src/ai/client.rs::tests::chat_stream_*`,
  `rust/api/src/server/search.rs::tests::*`, and `ui/tests/search.spec.ts`.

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
- After a successful unlock, the API calls `POST /api/v1/resume`; the broker
  clears the quiesce marker, runs deferred `.part`/staging cleanup and
  reports `deferredCleanup`. Any interrupted upload session answer a late
  chunk/commit with `409` until resume cleans its part.
- Quiesce also cancels active file move/copy jobs touching the dataset and
  defers their staging cleanup (their job state becomes `cancelled`).

## Share links (B1, FR-LINK)

Share links are download-only links to one file or folder ZIP; anonymous upload
is out of scope. Settings live in `node-settings.json` (`shareLinks`, schema
v8): `enabled` and `publicReach` default **false** after upgrade and
`maxExpiryDays` defaults to 90. Only an admin can enable them (`GET|PUT
/api/system/settings`; also exposed in `/settings/share-links` and as the
admin panel on `/files` → My links).

- **Listener**: `naslos-api` opens a second listener on `:8081`
  (`SHARE_LINKS_LISTEN`) whose router mounts only `/s/*`; there are no `/api`
  routes, no SPA and no auth middleware there. The chart renders a dedicated
  LAN/NetBird `IngressRoute` (`naslos-share-lan`) to `naslos-api:8081` with an
  `ipAllowList` of `networkPolicy.ingressPluginsCIDR` (LAN) plus
  `networkPolicy.netbirdCIDR`, `strip-client-identity` and
  `naslos-share-security-headers`; the UI route excludes `/s` and `/s/` (not
  `PathPrefix(/s)`, which would swallow `/settings`). No Authelia bypass is
  added to `/api` rules (SEC-21), and the API NetworkPolicy admits `:8081`.
- **Public reach**: admin opt-in requiring share links enabled, a managed
  domain with public app records (`appRecordsDdnsEntry`) and no installed app
  using the reserved `share` host label (`validate_subdomain` and the host
  claim check also reserve it). The API renders `https://share.<domain>/s/<token>`
  at runtime in the apps namespace with the domain's wildcard TLS Secret, a
  strip-identity middleware (clears `Remote-*`/`X-Naslos-Proxy-Secret`), share
  security headers (`Referrer-Policy: no-referrer`, `X-Robots-Tag: noindex`,
  no forwardAuth/ipAllowList) and a web→https redirect. DNS follows public app
  records: a CNAME to the domain's `appRecordsDdnsEntry` hostname using the
  same FR-DNS-09 ownership/conflict rules (adopted/foreign records are never
  overwritten; owned records are removed when public reach is disabled).
- **Tokens and passwords**: 256 random bits rendered as 64 lowercase hex
  characters; only the SHA-256 hash is stored. The URL is shown once; a lost
  link is replaced by creating a new one. Optional password (4–256 characters)
  is hashed with Argon2id and verified by `POST /s/{token}` (form-encoded or JSON), which sets
  an HttpOnly/Secure/SameSite=Lax cookie scoped to `Path=/s/<token>` and
  signed with a key derived from the API proxy secret (never the token).
- **Access lifecycle**: every access checks the feature switch, expiry,
  download limit, re-resolves the dataset GUID and re-resolves the creator via
  the broker as that uid, then verifies the bound kind/device/inode. A disabled
  creator, lost permission, locked dataset, expiry, revocation, replacement,
  unknown token or corrupt store all return the same generic 404 page.
- **Limits and headers**: per-IP (60/min) and per-link (120/min) rate limits,
  password backoff after 5 failed attempts (1s doubling to 300s), and a global
  4-concurrent-download semaphore answer 429 with `Retry-After`. Every response
  carries `Cache-Control: no-store`, `Referrer-Policy: no-referrer`,
  `X-Robots-Tag: noindex, nofollow`, `nosniff`, CSP and `X-Frame-Options: DENY`.
  Tokens are never placed in audit records or logs.
- **Downloads**: streamed through the broker `/api/v1/files/download` with
  `expectedInode`/`expectedDevice`; Range/If-None-Match/If-Range are forwarded.
  A download counts when its first byte is served (200/206, not 304/416); a
  `Range` continuation carrying the session cookie does not count again.
- **Management**: `GET /api/share-links` lists own links (admins all links with
  `owner`), `POST /api/share-links` creates and `DELETE /api/share-links/{id}`
  revokes (own or admin). The routes are signed-in baseline in `rbac.rs`, MCP
  tokens are refused, creation/revocation are audited by the generic
  middleware, and an unavailable audit log refuses creation fail-closed.
  Turning the feature off disables every link at once (access checks the
  setting on every request; `/s/*` answers 404 and management creation 503).
- **Storage**: `share-links.json` (`SHARE_LINKS_CONFIG`) on the state volume,
  written atomically at mode `0600`, holding token hashes, Argon2id password
  hashes and the owned public DNS state; corrupt/unreadable stores are copied
  aside and mutations fail closed (reads on `/s/*` become generic 404). Older
  builds ignore the file.

B1 tests: `share_links::tests::*` (token entropy/hash/plaintext, Argon2id,
expiry/limits, atomic/0600/corrupt store, rate limiter/backoff),
`tests/share_links.rs::*` (management/audit redaction, generic 404 for every
failure, feature-off, password/cookie/backoff, download counting + Range, rate
limits + concurrent cap, router isolation, settings/expiry/public reach),
`server::share_links::tests::*` (audit fail-closed, domain selection),
`routing::tests::public_share_route_is_isolated_with_security_headers_and_no_auth`,
`dnsrecords::private_exposure_tests::public_share_cname_follows_public_app_records_with_fr_dns_09_rules`,
`apps::tests::subdomain_validation`,
`fsops::tests::expected_inode_binding_refuses_a_replaced_file_and_folder`,
chart assertions in `scripts/audit.sh`, and mocked UI coverage in
`ui/tests/files.spec.ts`.

## Deployment and operations (A1/A2/A3/B1)

- `files.image.repository/tag/digest` in `values.yaml`,
  `values-installer.yaml` and `values-vm.yaml`; `scripts/pin-installer-values.py`,
  the release workflow digest/stale maps, `scripts/audit.sh`, and the Makefile
  all include the image (9 chart images).
- **Release status (2026-12-31):** `v0.9.0` and `v0.9.1` are tagged/released,
  and `v0.9.1` is deployed on the production node (Helm revision 98, Talos
  v1.15.0, Kubernetes v1.37.0) with the
  `ghcr.io/aessemops/naslos-files` package public like the other 8 chart
  packages (the provisioned node has no imagePullSecret). The 0.9.0/0.9.1 live
  drills remain pending; existing nodes whose `naslos-openldap-tls` predates
  the `naslos-openldap.<release-ns>.svc.cluster.local` FQDN SAN still need the
  live rotation below. Model
  connections are operator-supplied (cloud keys or a local Ollama/compatible
  server); indexing is off until enabled after a dry scan, provider+dataset
  consent and optional token cap.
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

## Remaining limitations / follow-ups

- Public search/ask (`/api/search`, `/api/search/ask`) and the live per-user
  permission re-check are implemented in C3 (see the section above and
  [search.md](search.md#c3-status-search-permissions-and-cited-ask)).
- Quiesce still ends every worker process (not only workers for the dataset);
  it cancels jobs/upload sessions for the dataset and defers their cleanup.
- `.naslos/` is visible over NFS.
- The immutable flag needs a filesystem that supports `FS_IOC_SETFLAGS` and
  `CAP_LINUX_IMMUTABLE`; if unavailable the ownership-check fallback applies.
- Listing skips non-UTF-8 and control-character names (they cannot be addressed
  through the JSON API); copying such a directory fails cleanly and leaves the
  source untouched.
- Tests for the A2 behavior: `fsops::tests::*` (path attacks, uploads, trash,
  ZIP manifest, cross-dataset copy), `server::file_handlers::tests::*`,
  `jobs::tests::*`, `tests/permissions.rs` (ACL/mode/owner fixtures),
  `api::server::file_api::tests::*`, `auth::tests::files_upload_chunk_*`,
  `rbac::tests::file_routes_*` and the route/audit contract tests in
  `rust/api/src/server/mod.rs`.
