# File browser, share links and per-dataset RAG — A0 spec and spike results

**Date:** 2026-12-30
**Branch:** `docs/a0-file-rag-spec-spikes` (A0, docs only)
**Scope:** A0 of the file-browser/share-link/RAG plan. Requirements are in
[spec.md](spec.md) §3.21–§3.23 (`FR-FILE`, `FR-LINK`, `FR-RAG`; implemented in
A1–A3/B1/C1–C3) plus the `/s/*` exception (SEC-21) and file-service trust
boundary (SEC-22). This document records the scratch-VM spikes only; no
production system was contacted or changed. Live drills and the 7-day soak on
the final candidate are pending operator approval; see
[1.0.0-candidate.md](1.0.0-candidate.md).

**Result: all A0 gates PASS.** Worker identity with POSIX ACLs and `openat2`
both work on the target platform, so A1 may start. The spikes produced four
implementation requirements for A1: drop the capability bounding set while
still privileged, include `CAP_LINUX_IMMUTABLE`, close index handles before
rollback rather than relying on ZFS to refuse, and apply the chunk cap derived
from the `sqlite-vec` benchmark.

## Environment

The spikes ran on the local QEMU/libvirt scratch VM in its installer profile,
using a temporary privileged pod on the scratch cluster and a temporary
file-backed ZFS pool whose vdev was a sparse file on the VM data disk (the
three dedicated 20 GiB data disks were left untouched).

| Item | Value |
| --- | --- |
| Node allocation | 4 vCPU, 8 GiB RAM (`MemTotal: 8113872 kB`, Kubernetes capacity `8113880Ki` memory / `4` cpu) |
| CPU model | AMD Ryzen 7 3700X 8-Core Processor (QEMU `host-passthrough`) |
| OS / kernel | Talos `v1.14.8`, kernel `6.18.67-talos` (amd64) |
| Kubernetes | `v1.37.0` |
| ZFS | OpenZFS `2.4.4-1` (`zfs-2.4.4-1`, `zfs-kmod-2.4.4-1`) |
| SQLite | `3.40.1` (Debian bookworm Python `sqlite3`/`sqlite3` CLI) |
| Vector extension | `sqlite-vec` `v0.1.9` loadable `vec0.so` (linux x86_64 release asset) |

The test pool/dataset used the regular pool defaults: `ashift=12`,
`compression=zstd`, `xattr=sa`, `acltype=posix`, `atime=off`.

## 1. Worker identity with POSIX ACLs on ZFS — PASS

**Test program.** A static helper started as root, then executed the worker
drop sequence before any path operation. The sequence that succeeded and left
the intended credential state was:

1. `prctl(PR_SET_NO_NEW_PRIVS, 1)`;
2. `prctl(PR_CAPBSET_DROP, cap)` for every capability `0..cap_last_cap` while
   still privileged;
3. `setgroups(supplementary groups)`, `setresgid(primary gid, ...)`,
   `setresuid(uid, ...)`;
4. `capset()` with inheritable/permitted/effective all zero and
   `PR_CAP_AMBIENT_CLEAR_ALL`;
5. `umask(0007)`, then path operations.

`/proc/self/status` after the drop (example uid/gid `10001:10000`, group
`10000`):

```text
Uid:    10001   10001   10001   10001
Gid:    10000   10000   10000   10000
Groups: 10000
CapInh: 0000000000000000
CapPrm: 0000000000000000
CapEff: 0000000000000000
CapBnd: 0000000000000000
CapAmb: 0000000000000000
NoNewPrivs: 1
```

**Finding for A1:** the capability bounding-set drop (`PR_CAPBSET_DROP`) needs
`CAP_SETPCAP`, so it must happen while the process still has root's capabilities
(before `setresuid`), or the bounding set is left populated. The sequence above
passes with all four capability sets zero and `NoNewPrivs: 1`.

**ACL fixture.** Dataset file owned `10001:10000`, effective mode `0660`
(created `0640`, then the `rw-` ACL mask sets the group bits), with
`u:10002:rw-`, `u:10003:r--`, `g:10004:r--` and mask `rw-`; setgid directories
owned `10001:10000` mode `2770`, one with a default ACL and one without.

| Identity | Operation | Result |
| --- | --- | --- |
| uid 10002 (named user `rw-`), gid 10002 | read / write file | both OK |
| uid 10002, gid 10000 | read / write file | both OK |
| uid 10003 (named user `r--`) | read / write | read OK; write `EACCES` |
| uid 10004, gid 10004 (named group `r--`) | read / write | read OK; write `EACCES` |
| uid 10005, gid 10005, supplementary group 10004 | read file | OK |
| uid 10006, gid 10006, supplementary group 10000 | read file | OK (file group `g::r--`) |
| uid 10007, no matching user/group | read / write | both `EACCES` |
| uid 10002, gid 10000, create in plain setgid dir | create file | owner `10002:10000`, mode `0660` (umask `0007`) |
| uid 10002, gid 10000, create in default-ACL setgid dir | create file | owner `10002:10000`, mode `0660`; default entries inherited (`u:10002:rw-`, `u:10003:r--`, `g::rw-`, `g:10004:r--`, `m::rw-`, `o::---`) |
| uid 10003 / uid 10004 in the default-ACL dir | create file | `EACCES` (directory ACL grants only `r-x`) |

**Conclusion:** POSIX ACLs and default inheritance on ZFS behave as Samba
requires. The tested worker sequence enforces them with no residual
capabilities. The exact new-file owner, group, mode and inherited ACL match
the expected Samba semantics.

## 2. `openat2` path safety — PASS

`openat2` was invoked from a dataset-root directory fd with
`RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS | RESOLVE_NO_XDEV`
(mask `0x0f`) as uid `10001` (and as root for the magic-link contrast). The
dataset contained a normal file, a subdirectory, relative/absolute/escaping
symlinks, a hard link and a nested child dataset.

| Path from dataset root | Full mask `0x0f` | Contrast |
| --- | --- | --- |
| `file` | OK | — |
| `dir/innerfile` | OK | — |
| `dir/../file` | OK (stays inside root) | — |
| `../outside` | `EXDEV` | `0x06` (no BENEATH/XDEV) opens it |
| `/etc/hostname` | `EXDEV` | `0x06` opens it |
| `link` (symlink to `file`) | `ELOOP` | `0x0b` (no NO_SYMLINKS) follows it OK |
| `link-abs` (symlink to `/etc/hostname`) | `ELOOP` | `0x0b` still `EXDEV` (BENEATH blocks escape) |
| `child/inner` (nested dataset) | `EXDEV` | `0x0e` (no NO_XDEV) opens it OK |
| `child` (nested dataset mountpoint) | `EXDEV` | `0x0e` opens it OK |
| `hardlink` (same dataset) | OK | — |
| `bad<0xff>-name` (non-UTF-8 component) | OK | — |
| `/proc/self/fd/0` with `NO_MAGICLINKS` | `ELOOP` | no mask opens it OK |

Cross-dataset hard-link creation (`ln` from parent dataset into the child
dataset) failed with `EXDEV`, as expected for distinct ZFS datasets.

**Conclusion:** the proposed flag set gives the required confinement on this
kernel/ZFS: no escape, no symlink following, no nested dataset traversal and no
magic links. `NO_XDEV` makes a nested dataset unreachable through its parent
(including the child mountpoint itself), which matches the requirement to list
nested datasets as separate roots. A `..` that stays inside the root is
allowed by `RESOLVE_BENEATH`; the API should still normalise it before storing
or auditing the path.

## 3. Immutable `.naslos/` flag on OpenZFS — PASS

`chattr +i` on a root-owned directory at the dataset root worked on OpenZFS
`2.4.4`; `lsattr -d .naslos` reported `----i-----------------`.

| Check | Result |
| --- | --- |
| `chattr +i .naslos` as root | OK (`CAP_LINUX_IMMUTABLE`) |
| Dataset owner (uid 10001, write permission on dataset root) renames `.naslos` | `EPERM` |
| Dataset owner creates a file directly in `.naslos` (root-owned, mode `0711`) | `EPERM` |
| Dataset owner creates/renames a file inside `.naslos/trash/10001` (owned by 10001, mode `0700`) | OK |
| Immutable flag after `zfs snapshot` + `zfs rollback` | still set |
| `zfs destroy -r` of the dataset while `.naslos` is immutable | succeeded |
| `chattr -i .naslos` afterwards | OK |

**Conclusion:** the planned design needs no fallback on this platform. A1 must
include `CAP_LINUX_IMMUTABLE` in the broker's minimum capabilities for
set/clear, and must never clear the flag to serve a user request. The flag
survives snapshots/rollbacks and does not block dataset destroy. Subfolders
remain writable for their owners.

## 4. SQLite across snapshot/rollback — PASS, with a quiesce requirement

The index fixture was a single SQLite database under
`.naslos/index/index.sqlite` with WAL mode, `synchronous=FULL`, an FTS5 table
and a `sqlite-vec` `vec0` table. Three scenarios were tested on a dataset
where `.naslos/` was immutable.

| Scenario | Procedure | Result |
| --- | --- | --- |
| A — snapshot with live WAL | 100 docs written while connection open (WAL/SHM present), `zfs snapshot`, 50 more committed, connection closed (WAL checkpointed away), `zfs rollback` | rc 0; reopened DB `PRAGMA integrity_check=ok`, docs/FTS/vector counts all 100; FTS match and vector nearest correct |
| B — clean closed snapshot | 110 rows, closed connection, snapshot, 20 more rows, close, rollback | rc 0; reopened counts all 110, integrity `ok` |
| C — rollback with open connection | 110 rows, snapshot, 5 more rows committed with the connection open, `zfs rollback` without closing | **rollback returned rc 0**; the still-open connection continued to report 115 rows, while a fresh connection reported 110 |

**Finding for A1/A2:** `zfs rollback` does NOT fail when a SQLite connection is
open; it leaves the open handle pointing at the old inode, so one process can
keep reading/writing data that is no longer in the dataset. The quiesce hook
(FR-FILE-07) must actively end workers and close index handles before
rollback/lock/unmount/destroy/promote/pool export; ZFS busy semantics cannot
be relied on. Opening a fresh connection after a successful rollback is
consistent (A and B).

## 5. `sqlite-vec` speed and per-dataset chunk cap

Benchmark: `sqlite-vec` `v0.1.9` loaded into SQLite `3.40.1` via Python
`sqlite3`, database on the ZFS dataset, WAL mode, `synchronous=NORMAL`,
`executemany` batches of 2,000, random `float32` vectors. Query is the
`vec0` k-nearest query with `k=10`; 5 warmup queries then 30 measured queries
(20 for the 1,536-dimension rows). Insert time includes NumPy vector
generation and batch commits.

| Dim | Chunks | Insert time | Insert/s | DB MiB | WAL MiB | Query p50 ms | Query p95 ms | Process max RSS MiB |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 384 | 10,000 | 0.39 s | 25,531 | 12.2 | 6.5 | 20.05 | 20.94 | 39.7 |
| 384 | 50,000 | 2.48 s | 20,122 | 74.7 | 7.7 | 116.75 | 137.94 | 39.7 |
| 384 | 100,000 | 5.14 s | 19,438 | 149.4 | 7.7 | 228.41 | 273.51 | 39.5 |
| 768 | 10,000 | 4.78 s | 2,093 | 30.3 | 6.7 | 40.66 | 43.00 | 45.5 |
| 768 | 50,000 | 26.75 s | 1,869 | 148.3 | 9.0 | 216.51 | 272.69 | 45.5 |
| 768 | 100,000 | 52.15 s | 1,918 | 296.5 | 9.0 | 427.47 | 462.84 | 45.6 |
| 1536 | 10,000 | 19.07 s | 524 | 60.3 | 13.3 | 81.87 | 90.61 | 57.2 |
| 1536 | 25,000 | 48.37 s | 517 | 150.8 | 15.3 | 215.31 | 241.69 | 57.1 |
| 1536 | 50,000 | 98.26 s | 509 | 295.5 | 17.8 | 434.18 | 493.11 | 57.0 |

The WAL is included because the benchmark measured while WAL mode was active
(e.g. `384/10k` is 12.2 MiB DB + 6.5 MiB WAL = 18.7 MiB total, above the
14.65 MiB raw float32 vector payload). Search is a linear scan, and latency
scales with vector dimension × chunk count (the `1536/50k` row has double the
vector payload of `768/50k` and takes about twice as long). The 4 vCPU / 8 GiB
node absorbed the largest run (295.5 MiB database + 17.8 MiB WAL = 313.3 MiB)
with a 57 MiB Python process peak; ZFS page cache usage is additional kernel
memory.
Insert throughput is reported for completeness; the API's embedding calls
dominate production indexing, not local insertion.

**Recommended cap (encoded in FR-RAG-14):** a per-dataset budget of 38.4M
vector scalars (about 146 MiB raw float32 vectors, ~157–166 MiB SQLite on disk
including WAL at these sizes):

```
max_chunks = min(100_000, floor(38_400_000 / embedding_dimension))
```

| Embedding dim | Chunk cap | Measured/scaled result |
| ---: | ---: | --- |
| 384 | 100,000 | 273.5 ms p95, 149.4 MiB DB + 7.7 MiB WAL |
| 768 | 50,000 | 272.7 ms p95, 148.3 MiB DB + 9.0 MiB WAL |
| 1536 | 25,000 | 241.7 ms p95, 150.8 MiB DB + 15.3 MiB WAL |

At the cap, name and keyword search stay available and the UI warns; the cap is
per dataset, so searching several datasets at the cap adds their query times.
These numbers are from the scratch VM (4 vCPU / 8 GiB, no GPU); A1/C2 should
re-check on the target node before release and can adjust the constant while
keeping the same formula.

## Cleanup

Temporary pod, temporary egress NetworkPolicy, file-backed pool, dataset tree
and vdev file were removed after the spikes. No scratch test data or secrets
remain in the repository; all node facts above are generic environment
details.
