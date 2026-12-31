# Naslos Documentation

Naslos is a NAS distribution built on **stock Talos Linux**. The OS stays
immutable and API-managed: everything Naslos adds (ZFS, shares, identity, the app
catalog, monitoring, notifications, backup) ships as a Kubernetes workload, a
Helm chart, or an Image Factory schematic, so `talosctl upgrade` keeps working.

This index is the entry point. Each document is self-contained: read them in
order for the full picture, or jump to the topic you need.

## Start here

| If you want to... | Read |
| --- | --- |
| Set up or run a NAS (no terminal) | [user-guide.md](user-guide.md) |
| Know what Naslos must do | [spec.md](spec.md) |
| Understand how the pieces fit | [architecture.md](architecture.md) |
| Call the API | [api.md](api.md) |
| Build or run it | [development.md](development.md), [deployment.md](deployment.md) |
| Operate a live node | [operations.md](operations.md) |

## Document index

| Document | Covers | Status |
| --- | --- | --- |
| [user-guide.md](user-guide.md) | **User manual**: desktop-installer getting started, first browser login, the `/setup` wizard (Easy vs Advanced, skipping/resuming/re-running), everyday Files/Home/Apps/Folders/shares/users/backups/updates/alerts/monitoring, replacing a disk, unlocking encrypted datasets after a reboot, NetBird remote access (policy, rescue path, phones/laptops) and recovery/DR | New |
| [spec.md](spec.md) | **Normative system specification**: requirements (FR/SEC/NFR IDs), API and data contracts, acceptance criteria, conformance | Authoritative |
| [architecture.md](architecture.md) | Design principles, system-context / deployment / component diagrams, data flows, trust map | Rebuilt |
| [api.md](api.md) | HTTP API surface of `naslos-api` and `naslos-agent`, env vars, error format; `/api/files/*`, `/api/share-links/*`, `/api/search`, `/api/search/ask` and `/api/ai/*` implemented (FR-FILE-08/09/10, FR-LINK, FR-RAG) | New |
| [1.0.0-candidate.md](1.0.0-candidate.md) | 1.0.0 candidate readiness: release notes, security/opt-in defaults and limitations, validation matrix, 0.9.0→1.0.0 drill/soak checklist, node-settings N-1 rollback, operator approval checklist | **Pending drills/soak approval** (0.9.0 merged on master; not tagged/deployed) |
| [bootstrap.md](bootstrap.md) | Image Factory schematic, ZFS + NetBird extensions, boot-time pool import, upgrades | New |
| [storage-zfs.md](storage-zfs.md) | ZFS pools, datasets, zvols, snapshots, topology advisor, Talos gotchas | New |
| [dataset-encryption.md](dataset-encryption.md) | ZFS native encryption: Secret-backed raw-key custody, dataset create, keystatus, explicit unlock/lock, encrypted send, Buddy threat-model comparison, migration (FR-ENC) | Raw-key path implemented; passphrase/send/migration `[OPEN]` |
| [iscsi.md](iscsi.md) | iSCSI target spike: Talos kernel constraint, userspace `tgt` vs a system extension, go/no-go gates, privilege and NetworkPolicy review | Spike (`[OPEN]`) |
| [nvmeof.md](nvmeof.md) | NVMe-oF TCP spike: Talos `nvmet` evidence, SPDK and extension alternatives, security, performance, failure modes, go/no-go | Spike |
| [identity-sso.md](identity-sso.md) | Single sign-on: Authelia, OpenLDAP, Samba hash sync, RBAC groups, 2FA | Rebuilt (replaces `authentication.md`) |
| [external-directory.md](external-directory.md) | Optional external LDAP source (FR-EXT): phase-1 configuration, TLS, search bases, uid/gid mapping, AD/Kerberos roadmap | New |
| [rbac-audit.md](rbac-audit.md) | Read-only/operator/admin role model, route classification, append-only hash-chained audit log (FR-RBAC/FR-AUD); implemented baseline file/share-link/search routes | Phase 2 + audit v1 implemented; delegation/auth/UI phases open |
| [shares.md](shares.md) | SMB / NFS / Time-Machine share model, generated configs | New |
| [files.md](files.md) | File broker (`naslos-files`, FR-FILE): A1 broker + A2 file API (routes, worker isolation, openat2 confinement, downloads/ZIP64, preview safety, resumable uploads, trash/purge, jobs, quiesce), A3 `/files` UI, B1 share links (FR-LINK: isolated `/s` listener, tokens/passwords/limits, LAN + public reach), C2/C3 index + search/cited Ask and deployment | A1–A3/B1/C1–C3 implemented |
| [search.md](search.md) | Per-dataset search and cited answers (`FR-RAG`): C1 model connections/presets/egress, `naslos-keys` key custody, node-settings v9 migration, C2 indexing/extraction, C3 search/Ask API, streaming/permission/injection model, UI, audit and tests | C1+C2+C3 implemented |
| [file-browser-rag-spike.md](file-browser-rag-spike.md) | A0 spec/spikes for the file browser, share links and per-dataset RAG (`FR-FILE`/`FR-LINK`/`FR-RAG`): worker identity + POSIX ACLs, `openat2`, immutable `.naslos/`, SQLite snapshot/rollback, `sqlite-vec` benchmark/chunk cap, node CPU/RAM | A0 spike; A1–A3/B1/C1–C3 implemented |
| [easy-mode.md](easy-mode.md) | Easy mode: setup state/shell and redirect, the `/setup` first-run wizard and storage consent, Easy Home health cards, Easy Apps curated grid, folder picker and plain-language exposure, composed Folders (dataset/share/ACL/schedule, transactional create, typed-confirmation delete), and the shared Remote access page / wizard step 7 (FR-EASY, FR-SETUP, N5); the walkthrough is in [user-guide.md](user-guide.md) | E1–E5 implemented |
| [nfsv3.md](nfsv3.md) | Why NFSv3 is not served, and what would be required | Current |
| [acl.md](acl.md) | Dataset/share ACL decision spike: POSIX presets vs NFSv4 + Samba mapping, migration fallout, recommendation | New |
| [terminal.md](terminal.md) | Web terminal: exec scoping, RBAC, terminal namespace | New |
| [disaster-recovery.md](disaster-recovery.md) | Fresh install → config import → pool import → cloud restore, and how each secret is recovered |
| [buddy-backup.md](buddy-backup.md) | Buddy Backup: owner-to-owner encrypted backup, enrollment, verify/restore | New |
| [cloud-backup.md](cloud-backup.md) | S3-compatible encrypted ZFS backup: providers (B2/S3/R2/MinIO), bucket and credential setup, private endpoints, retention, verify, fresh-NAS DR | New |
| [app-catalog.md](app-catalog.md) | App catalog: git chart repositories, `naslos-app.yaml`, install lifecycle, exposure/routing, domains/certs, privileged namespace | Rebuilt |
| [datasets-isolation.md](datasets-isolation.md) | Isolating installed apps from the shared datasets root (D3/F1): current model, options, migration, residual risk | Current |
| [virtual-machines.md](virtual-machines.md) | QEMU/KVM supervisor: VM datasets, firmware, NAT port forwards, noVNC console, cloud-init, ISO library, snapshots | New |
| [vm-lan-bridge.md](vm-lan-bridge.md) | VM LAN bridge design spike (`FR-VMT-04`): Talos `BridgeConfig`, tap attach, lockout-safe rollout, installer/UI surface, isolation | Spike (`[OPEN]`) |
| [gpu.md](gpu.md) | GPU support spike: Talos extensions and the schematic id, device plugins vs `hostPath`, PSA, API/UI design, security, phased rollout, `[OPEN]` `FR-GPU` proposals | Spike (`[OPEN]`) |
| [netbird.md](netbird.md) | NetBird remote access (D6–D8): `siderolabs/netbird` Talos extension and schematic id (N1), `ExtensionServiceConfig` restart/replacement semantics, enrolment API/key custody/status/alerts (N2), managed dashboard/DNS/routes (N3), Private app exposure (N4), shared Remote access UI + wizard step 7 (N5), policy, rescue path, docs/spec reconciliation (N6) and scratch-VM drill plan | N1–N6 implemented |
| [dynamic-dns.md](dynamic-dns.md) | Dynamic DNS and declarative DNS providers: provider YAML, entries, credential Secrets, drivers, egress | New |
| [mcp.md](mcp.md) | MCP server: Streamable HTTP endpoint, scoped tokens, destructive-tool guard, audit | New |
| [monitoring.md](monitoring.md) | Live metrics API and dashboard; node/workload measurement without Prometheus | New |
| [reporting.md](reporting.md) | Bounded historical reporting (24 h / 7 d / 30 d, embedded append-only store, API and dashboard card, no Prometheus) | Implemented subset (`FR-RPT-06…07` `[OPEN]`) |
| [notifications.md](notifications.md) | ntfy + webhook + SMTP + syslog alert channels: routing, severities, defaults, target policy | New |
| [deployment.md](deployment.md) | Prerequisites, Make targets, Helm values walkthrough | New |
| [installer-contract.md](installer-contract.md) | Install pack format and stable interfaces for the desktop installer (FR-INSTALL) | New |
| [operations.md](operations.md) | Day-2: LDAP backup/restore, troubleshooting, administrator-lockout recovery | New |
| [development.md](development.md) | Repo layout, how to build, extend the catalog and shares | New |
| [ui-design-system.md](ui-design-system.md) | UI tokens, responsive shell, shared components, forms/tables, a11y checklist | New |
| [AUDIT-2026-11-23.md](AUDIT-2026-11-23.md) | **Current full code review** (v0.7.1): findings per subsystem, verified blockers, ordered remediation plan | Current |
| [AUDIT-2026-11-11.md](AUDIT-2026-11-11.md) | Full audit of v0.3.21 against the live node, audit only | Superseded |
| [AUDIT-2026-10-24.md](AUDIT-2026-10-24.md) | Post-Rust migration security and best-practice audit | Superseded |
| [AUDIT-2026-09-19-REPORT.md](AUDIT-2026-09-19-REPORT.md) | The pre-Rust audit and fix report | Superseded |

The detailed working documents behind the earlier reports are archived under
[`archive/`](archive/) and kept for traceability. Historical implementation plans
live in [`plans/`](plans/).

## Reading order

For setting up and running a node, start with the
[user manual](user-guide.md). The list below is the engineering reading order:

1. **[spec.md](spec.md)**: the normative requirements and contracts everything
   else implements.
2. **[api.md](api.md)** and **[development.md](development.md)**: the concrete
   contracts and where the code lives.
3. **[bootstrap.md](bootstrap.md)** and **[storage-zfs.md](storage-zfs.md)**:
   how the OS image and storage are built.
4. **[identity-sso.md](identity-sso.md)** and **[shares.md](shares.md)**: how
   users log in everywhere.
5. **[app-catalog.md](app-catalog.md)**, **[virtual-machines.md](virtual-machines.md)**,
   **[monitoring.md](monitoring.md)**, and **[notifications.md](notifications.md)**:
   feature docs.
6. **[deployment.md](deployment.md)** and **[operations.md](operations.md)**:
   run and operate it.

## Conventions

- All diagrams are ASCII and render in any Markdown viewer.
- "Talos" always refers to stock Talos Linux; "Naslos" is the integration layer
  on top (schematic, chart, agents).
- Authenticated services run in the `naslos` namespace; hostNetwork and
  privileged workloads (agent, samba, nfs, terminal, naslos-files) run in `naslos-privileged`
  (AUDIT-M6). Installed apps run in `naslos-apps` (PSA `baseline`); apps that
  declare `privileged: true` (VPN sidecars) run in `naslos-apps-priv` (PSA
  `privileged`). Documents name the namespace where it matters.
- Command examples assume `kubectl`, `talosctl`, and `helm` are available and
  pointed at the right cluster.
- `[OPEN]` marks work that is specified but not implemented yet.
