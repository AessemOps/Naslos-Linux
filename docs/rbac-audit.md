# RBAC roles and audit log

Status: **Phase 2 + audit v1 implemented**. `rust/api/src/rbac.rs` derives the
role per request and enforces the authoritative per-route minimum in one
`require_role` middleware; `rust/api/src/audit.rs` writes the append-only
JSONL chain and exposes the admin-only query/verify/export routes. Phase 2 is
behavior-preserving: every owner route is classified **admin**, so
`naslos_admins` keeps its full surface and `naslos_users` still receives
`403`, except the implemented signed-in baseline `/api/files/*`,
`/api/share-links/*`, `/api/search` and `/api/search/ask` families (FR-FILE,
FR-LINK, FR-RAG; MCP tokens refused); operator/read-only route delegation is
Phase 4.

Still open: Authelia admission of `naslos_readonly`/`naslos_operators` and the
operator 2FA rule (FR-RBAC-09), MCP scope-to-route-role parity once routes are
delegated (FR-RBAC-07), terminal/VNC and Buddy peer audit coverage plus
background/system actors (FR-AUD-03/10), and the role-aware UI plus audit
viewer. Requirements are tracked as `FR-RBAC-01…` and `FR-AUD-01…` in
[spec.md](spec.md).

“RBAC” here means **application authorization for Naslos API users**, not
Kubernetes RBAC (the chart's `Role`/`ClusterRole` objects are unrelated and
keep their current least-privilege rules).

## 1. Goals and non-goals

Goals:

- Add three privileged roles — **read-only**, **operator**, **admin** — on top
  of the existing authenticated baseline, without weakening the SEC-3/SEC-10
  proxy gate or the existing owner/admin gate.
- Enforce authorization in **one middleware after authentication**, with every
  route explicitly classified and deny-by-default for anything unclassified.
- Keep identity management, credentials, security configuration, destructive
  platform operations and the audit trail **owner-only** (admin).
- Record every mutating action in an append-only, tamper-evident audit log with
  actor, source, timestamp, outcome and request correlation.
- Make an audit-write failure **fail closed**: a mutation is never accepted
  without a durable audit record.

Non-goals for this stage:

- No runtime code, chart change, LDAP group creation or Authelia rule change.
- No per-dataset or per-share ACL model (that is P0 item 4; this design only
  assigns the future ACL editor routes a minimum role).
- No SIEM/log-shipping integration, no external audit database, no Prometheus.
- No replacement of the MCP token scopes (FR-MCP-03) or the MCP call audit
  (FR-MCP-07); the durable audit log complements them.

## 2. Current state

| Layer | Implemented |
| --- | --- |
| Proxy authentication | Traefik forwardAuth → Authelia → OpenLDAP; the API trusts `Remote-*` headers only from `TRAEFIK_CIDR` with the proxy secret (SEC-3/SEC-10) |
| Groups | `naslos_admins` (owner gate), `naslos_users` (authenticated baseline), and the parsed-but-not-yet-admitted `naslos_operators`/`naslos_readonly`. Authelia's `users_filter` still admits only the first two (FR-RBAC-09) |
| Role enforcement | One `require_role` middleware after `require_auth`, reading the authoritative `(method, path) → minimum` table in `rust/api/src/rbac.rs`; an unknown route/method is admin. Phase 2 keeps every owner route admin |
| Route groups | `public` (`/api/health`, `/api/ready`), the Buddy peer API and `/mcp` with their own guards, the authenticated user+owner routers, and the in-process `internal_router` used only by MCP dispatch |
| MCP | Bearer tokens with `read` < `write` < `full` scopes; `tools/list` and `tools/call` re-check the scope; identity/credential/egress tools are `full` behind a reviewed `write` allowlist; the dispatcher injects the scope's synthetic role (read-only/operator/admin) and writes a durable audit record per call (no arguments) |
| Audit | `rust/api/src/audit.rs`: append-only JSONL segments, SHA-256 chain, begin/end for HTTP mutations (appends run on the blocking pool, never under the async runtime), denied requests including role-denied safe GETs, MCP calls, terminal session open/close and audit reads; admin-only `GET /api/audit`, `/verify`, `/export`; retention and fail-closed failure semantics; a failed verify marks the log degraded before returning |

The UI still labels `naslos_users` as “read-only”, but that group only reaches
the dashboard, metrics and `/api/auth/me`; every inventory GET (shares, pools,
apps, disks) stays on the admin router until Phase 4. The **read-only role is
a new, privileged group**, not `naslos_users`. The misleading label is a
Phase 5 UI change.

## 3. Role model

Roles are ordered; a higher role is always a superset of the lower ones.

| Role | Group (new) | Intent |
| --- | --- | --- |
| **Authenticated baseline** | `naslos_users` | Signed-in user with no privileged role: dashboard, metrics, own identity. Not part of the privileged hierarchy |
| **Read-only** | `naslos_readonly` | Inspect operational state and configuration that contains no secret material |
| **Operator** | `naslos_operators` | Read-only plus day-2, workload-scoped operations that are reversible or confirmed and scoped to a named workload |
| **Admin** | `naslos_admins` | Everything, including identity, credentials, security configuration, destructive platform operations and the audit trail |

### 3.1 Mapping from Authelia

- Role is derived **per request** from the trusted `Remote-Groups` header,
  case-insensitively. The header is already only accepted with the proxy secret
  from the Traefik CIDR (SEC-3/SEC-10).
- Precedence: `naslos_admins` → admin; else `naslos_operators` → operator; else
  `naslos_readonly` → read-only; else authenticated baseline, regardless of
  other groups.
- A user in several of the new groups gets the highest role. `naslos_admins`
  never loses its current access.
- No role is inferred from email, display name, path, query string or request
  body. No client-supplied header other than the proxy-injected `Remote-*`
  family can grant a role.
- Roles are not cached in a session or a process-global map: the header set is
  re-evaluated on every request. Revoking a group takes effect on the next
  request (an already-issued Authelia session still lives until its normal
  expiry/inactivity limit, which is the existing SSO caveat).
- Until `naslos_operators`/`naslos_readonly` are added to Authelia's
  `users_filter`, a user in only one of those groups cannot log in at all.
  Until they are added to the two-factor subject list, an operator can open a
  one-factor session. Both are deliberate future auth changes, not part of
  this design-only pass.

### 3.2 What each role may do

| Area | Read-only | Operator | Admin |
| --- | --- | --- | --- |
| Dashboard, metrics, own identity | yes | yes | yes |
| Inventory/status GETs (pools, datasets, disks, shares, apps, jobs, VMs, images, network, DDNS entries without credentials, domains/cert metadata, user/group listings) | yes | yes | yes |
| Log streams (`/api/ws/logs`) | no | yes | yes |
| Terminal exec (`/api/ws/exec`) | no | no | yes |
| VM create/update/start/stop/restart/snapshot/restore, image import/upload/delete, VNC console | no | yes | yes |
| Share create/update/delete/apply and folder operations | no | yes | yes |
| Share links: list/revoke own links, create own links; admins see/revoke all (`/api/share-links/*`, baseline FR-LINK-08) | own only | own only | all |
| Dataset create/snapshot, dataset registry add/remove, pool import | no | yes | yes |
| Pool destroy, device add/remove, dataset destroy | no | no | yes |
| App install/update/configure (non-privileged), app jobs, catalog reads | no | yes | yes |
| VM delete, app uninstall, privileged install, exposure/SSO/auth changes, chart sources, namespace pool | no | no | yes |
| Dynamic-DNS entry create/update/delete (credentials), provider config | no | no | yes |
| Domains, ACME certificates, SSO promotion | no | no | yes |
| Notification settings and test push | read only | test/enable non-secret routing | credentials and secret-bearing channels |
| Host network changes, system upgrade/reboot/operations | no | no | yes |
| Users/groups/passwords/enable/disable | listings only | listings only | yes |
| MCP settings and tokens | no | no | yes |
| Buddy peers/identity/restore | no | no | yes |
| Buddy send, jobs cancel, schedules | reads | run/cancel/schedule | yes (plus peers/identity/restore) |
| Audit log read/verify/export | no | no | yes |
| Config export/import | no | no | yes |
| Dataset encryption keys, external directory/Kerberos config | no | unlock/lock (future) | key custody and directory config |

This table is the **policy**; the implementation keeps the authoritative
per-route `(method, path) → minimum role` table in code next to the router and
tests it against the route inventory. A prose table would drift.

## 4. Route classification

### 4.1 Existing route groups

| Router | Routes | Minimum role |
| --- | --- | --- |
| `public` | `/api/health`, `/api/ready` | none |
| Buddy peer API | `/api/buddy/v1/*` | peer Ed25519 key, not the role model |
| MCP endpoint | `/mcp`, `/mcp/` | MCP bearer token scope, not the role model |
| `user_routes` | `/api/auth/me`, `/api/dashboard`, `/api/metrics`, `/api/account/*`, `/api/setup/state`, `/api/files/*`, `/api/search`, `/api/search/ask` | authenticated baseline (file and search routes refuse MCP tokens) |
| `owner_routes` | every other `/api/*` route, including `/api/audit*`, `/api/ai/*` and the `/api/{*rest}` 404 catch-all | **admin (Phase 2)**; Phase 4 lowers individual entries in the `ROUTES` table (AI routes stay admin) |
| `internal_router` | the same handlers without HTTP auth, used only by MCP dispatch | MCP scope re-check plus the dispatcher's own durable audit; never mounted on the listener |

Classification is by **(HTTP method, path pattern)**, not path alone:

- A path may have methods at different minimum roles (for example
  `GET /api/apps/{name}` read-only, `PUT` operator, `DELETE` admin).
- Safe methods (`GET`, `HEAD`, `OPTIONS`) never exceed read-only on a route
  that read-only may use; an unsafe method must be explicitly assigned
  operator or admin. A non-mutating `POST` (for example the topology advisor)
  needs an explicit read-only exception and a comment.
- An unknown route or an unclassified method falls into the **admin** bucket,
  never the public or read-only bucket. The `/api/{*rest}` fallback stays
  behind `require_auth` and answers 404, so route existence is not leaked.
- `OPTIONS` is not a CORS preflight surface (there is no CORS); it follows the
  same role check as the path.

### 4.1.1 Implemented baseline file routes (`FR-FILE-08`)

Every `/api/files/*` route is explicitly `Baseline` in `rust/api/src/rbac.rs`:
`GET /api/files/roots`, `/list`, `/stat`, `/download`, `/preview`, `/trash`;
`POST /api/files/mkdir`, `/rename`, `/move`, `/copy`, `/delete`,
`/trash/restore`, `/trash/empty`, `/upload/begin`,
`/upload/{sessionId}/commit`; `PUT /api/files/upload/{sessionId}/chunk`;
`DELETE /api/files/upload/{sessionId}`; `GET /api/files/jobs`,
`GET/DELETE /api/files/jobs/{id}`. Literal `begin` is registered before the
parameterized session route and its own `/commit` and `/chunk` routes (the
chunk route is the only file-browser binary-body exemption and is skipped by
the audit middleware; begin/commit/cancel are audited). The handlers refuse
MCP `mcp:*` identities with `403` because MCP tokens have no POSIX uid/gid.

### 4.1.3 Implemented search and cited-Ask routes (`FR-RAG-16..21`)

`POST /api/search` and `POST /api/search/ask` are explicitly `Baseline` in
`rust/api/src/rbac.rs`; the per-dataset indexing admin routes under
`/api/ai/*` remain `Admin`. Both search routes refuse MCP `mcp:*` tokens with
`403` (no POSIX identity) and rely on the broker's per-hit worker permission
check rather than any admin role bypass. Because they carry JSON request
bodies they are `POST` and are audited by the generic middleware (unsafe
method, fail-closed while the log is degraded): route actions are
`search.create` (`/api/search`) and `search.ask.create` (`/api/search/ask`).
Ask also writes an explicit `search.ask.question` record with the actor,
dataset GUID/name, provider, connection id, model and scope; **question text,
answer text, history, passages and provider bodies are never recorded**.
Malformed bodies return `400` before the per-user rate limit is consumed.

### 4.1.2 Implemented AI model-connection routes (`FR-RAG-01..04`)

Every `/api/ai/*` route is `Admin` in `rust/api/src/rbac.rs` and audited by the
generic middleware: `GET/POST /api/ai/connections`,
`PUT/DELETE /api/ai/connections/{id}`, `POST /api/ai/connections/test` and
`POST /api/ai/connections/{id}/test`. The handlers also refuse MCP `mcp:*`
tokens with `403` (they are not MCP tools and can mint/read no key material).
Action names are `ai.connections.create`, `ai.connections.update`,
`ai.connections.delete` and `ai.connections.test`; id-bearing routes record the
connection id as `action.target`. Request bodies (including `apiKey`), prompts,
answers and provider response bodies are never recorded; the test handler maps
provider failures to a sanitized status/code only.

### 4.2 P0 route families (implemented; still admin under Phase 2)

The P0 route families are implemented and remain **admin-only** under Phase 2;
the table below records their intended minimum role for the Phase 4
delegation, to be confirmed per route when delegation lands.

| P0 item | Planned surface | Read-only | Operator | Admin |
| --- | --- | --- | --- | --- |
| 1. Snapshot/scrub/SMART schedules | schedule CRUD, run-now, scrub status, SMART test scheduling | GET schedules/runs/results | create/update/delete policies, run snapshot, start scrub, schedule short test | long-test policy changes if they can affect availability; pool device changes remain admin |
| 2. Replication / rsync / cloud sync | tasks, credentials, runs, retry/cancel | GET tasks/jobs/results | create non-secret task, run/retry/cancel/pause | endpoints and credentials (secret material), destructive target changes |
| 3. Dataset encryption | create encrypted dataset, unlock/lock, key custody | encryption status | unlock/lock an existing dataset | create with key custody choice, export/rotate keys, change passphrase policy |
| 4. ACL editor | dataset/share ACL and effective-access preview | GET ACL/effective access | apply presets/ACL entries within guardrails | owner/inheritance changes, anything that can lock out the service account |
| 5. External directory / Kerberos | external LDAP/AD config, keytabs, idmap | status/health only | none | all configuration and credentials |
| 6. Alert channels / reporting | SMTP/webhook/SNMP/syslog channels, history | GET channels/history | test send, non-secret routing | channel credentials and secret-bearing URLs |
| 7. Config export/import | export bundle, import/restore | none | none | export and import (contains config/secrets; import is destructive) |

### 4.3 Owner-only routes stay owner-only

The following surfaces require **admin** and must never be delegated to
read-only or operator, even if a future route is a GET:

- Users, groups, passwords, enable/disable, and any identity write.
- MCP settings and token create/revoke.
- Dynamic-DNS entries, provider credentials and any secret-bearing setting.
- Domains, ACME certificates and SSO promotion.
- Chart sources, app exposure/SSO/auth changes, privileged installs, app
  uninstall, namespace pool changes.
- Host network changes, system upgrade/reboot/operations.
- Pool destroy, device add/remove, dataset destroy.
- Easy-mode folder create/delete (`/api/folders`): Easy mode only composes
  UI and keeps the admin-only scope of the underlying dataset/share routes.
- Buddy peer authorization, identity key creation/overwrite, restore.
- Audit log read/verify/export.
- Config export/import.
- Dataset encryption key custody and external directory/Kerberos config.
- Terminal exec (the host shell is effectively admin-level access).

Reads that remain admin-only include anything that reveals credentials, key
material, token metadata, peer identities, or the audit trail. User/group
**listings** (no hashes or secrets) may be read-only because operators need
them to configure share access; every user/group **mutation** stays admin.

## 5. Enforcement design

### 5.1 Middleware order

```
Traefik forwardAuth (Authelia, 2FA for privileged groups)
  → require_auth           (SEC-3/SEC-10, CSRF SEC-15, JSON body rule)
  → audit_begin            (unsafe methods only; after identity, before role)
  → require_role(min)      (read-only | operator | admin)
  → handler
  → audit_end              (same correlation id; denied outcomes included)
```

- `require_auth` and the SEC checks are unchanged. **No route bypasses them**,
  including the new role layers.
- `audit_begin` runs before `require_role` so a **denied mutation is audited**
  with the authenticated actor and the refusal.
- The role check runs after authentication, so a missing identity is `401`
  (unchanged) and an authenticated user with too low a role is `403` with the
  existing JSON error body (the string `"Forbidden"`). A 401 must never be
  turned into a 403 or vice versa.
- Handlers must not perform ad-hoc role checks. A handler that needs the actor
  reads the stashed `UserInfo`/role for audit fields only; enforcement is the
  middleware.
- Public routes and the Buddy peer API keep their own guards; `/mcp` keeps
  its bearer guard and scope re-checks.

### 5.2 Route registration and deny-by-default

Implementation shape (shipped):

- `rust/api/src/rbac.rs` holds the authoritative `ROUTES` table; one
  `require_role` middleware after `require_auth` looks up the request's
  `(method, path)` and enforces the minimum. `internal_router()` keeps the
  handlers for MCP dispatch without the HTTP auth layers.
- Every existing owner route is `Admin` in Phase 2. Phase 4 moves route
  families out of that bucket one at a time; nothing is moved to read-only or
  operator without a test.
- The `/api/{*rest}` catch-all stays auth-gated and role-checked by the router
  it belongs to (admin bucket by default), so an unknown path cannot become a
  probe.
- Add a contract test that walks the route inventory and fails if any route
  has no minimum role, or if an unsafe method is assigned read-only without a
  documented exception.

### 5.3 Method-level matrix

| Method/route class | Read-only | Operator | Admin |
| --- | --- | --- | --- |
| Safe GET/HEAD on non-sensitive inventory | yes | yes | yes |
| Safe GET/HEAD on secret/security surfaces (users/groups is the listing exception) | no | no | yes |
| Unsafe method on a workload the role owns (VM, share, app, dataset create, snapshot, schedule) | no | yes | yes |
| Unsafe method on platform/security/identity/credential surfaces | no | no | yes |

### 5.4 MCP parity

MCP bypasses Authelia and the HTTP role middleware by design (a programmatic
client cannot complete 2FA), so the dispatcher must not become a privilege
escalation path:

- Existing scope rules stay authoritative: `read` cannot call write tools,
  `write` cannot call identity/credential/egress tools or destructive tools,
  and `full` tools still require the `confirm` argument (FR-MCP-03/04).
  Every `write` tool is on the reviewed allowlist in
  `rust/api/src/mcp/tools/mod.rs`; identity, credential, trust-enrollment and
  arbitrary-egress tools are `full` (R-009). Existing `write` tokens must be
  reissued as `full` for that access.
- The dispatcher injects the scope's synthetic role (`read` → read-only,
  `write` → operator, `full` → admin). The registry level is checked first,
  so a `write` token cannot reach an owner-only admin tool today; when Phase 4
  lowers routes to operator/read-only, the route's minimum role remains the
  second check. `full` remains administrator-equivalent without 2FA and must
  be documented as such.
- The dispatcher must keep re-checking on `tools/call`; `tools/list` filtering
  is not enforcement.
- The synthetic identity injected into `internal_router` must carry the
  effective role for audit, but the internal router must stay unreachable from
  the HTTP listener (proved by
  `forged_identity_cannot_bypass_the_public_auth_layers`).

## 6. Migration and compatibility

### 6.1 Phases

| Phase | Change | Behavior change |
| --- | --- | --- |
| 0 | Design doc + `[OPEN]` requirements | none |
| 1 | Audit sink and generic audit middleware (method/path based; no role classification) | mutations are audited; an audit failure refuses the mutation |
| 2 (**implemented**) | Role parser, `require_role` middleware, authoritative `ROUTES` table, audit v1; **every current owner route is in the admin bucket**; `naslos_users` stays baseline | none: `naslos_admins` keeps full access, `naslos_users` and both new groups still get 403 on owner routes |
| 3 (**open**) | Add `naslos_operators` and `naslos_readonly` as optional LDAP groups; extend Authelia `users_filter` and the 2FA subject list; `/api/auth/me` adds `role` (additive); UI labels corrected | users without the new groups see no change; admins are unaffected |
| 4 (**open**) | Reclassify route families from the admin bucket to read-only/operator per §4, one family per PR, with tests and docs | only users placed in the new groups gain access |
| 5 (**open**) | Role-aware UI (hide/disable controls; the API still enforces) and the audit viewer | presentation only |

Phase 2 is intentionally a no-op release gate: it proves the middleware and
admin compatibility before any route is delegated.

### 6.2 Compatibility matrix

| Groups on the user | Effective role | Owner routes today |
| --- | --- | --- |
| `naslos_admins` | admin | unchanged: allowed |
| `naslos_users` | baseline | unchanged: 403 |
| `naslos_users` + `naslos_operators` | operator | Phase 2: 403 (routes still admin); Phase 4: operator routes |
| `naslos_readonly` (once admitted by Authelia) | read-only | Phase 2: 403; Phase 4: read-only routes |
| no group | baseline (Authelia rejects login) | n/a |
| admin + operator + read-only | admin | unchanged: allowed |

Guarantees for existing admins:

- `naslos_admins` is checked first and always maps to admin; no new group is
  required.
- The current owner gate is the default bucket in Phase 2, so every route
  remains reachable exactly as before until deliberately reclassified.
- The 401/403 status split, the JSON error shape and the SEC-10 proxy gate do
  not change.
- `/api/auth/me` only gains a `role` field; existing fields keep their names
  and shape.
- MCP tokens, Buddy peer keys and the installer's admin login are untouched.

### 6.3 Rollback

- Remove a user from `naslos_operators`/`naslos_readonly`; they fall back to
  baseline immediately on the next request (subject to the Authelia session).
- Deleting the new LDAP groups is safe: no existing route depends on them.
- The role middleware itself has no global bypass. If a reclassification is
  wrong, revert that family's classification commit; admin access is never
  affected.
- Audit-log data is never deleted to roll back a deployment. If the audit
  subsystem is broken, mutations fail closed and the incident is handled as
  an outage, not by disabling the log.

## 7. Audit log design

### 7.1 Storage and format

- Location: `AUDIT_DIR` (default `/var/lib/naslos/audit/`) on the existing
  state volume (the `naslos-shares-config` PVC mounted at
  `/var/lib/naslos`). Directory mode `0700`, files `0600`, owned by the API's
  non-root user. `AUDIT_DIR`, `AUDIT_RETENTION_DAYS`, `AUDIT_MAX_BYTES`,
  `AUDIT_SEGMENT_BYTES` and `AUDIT_MIN_FREE_BYTES` are chart values
  (`api.auditDir`, `api.auditRetentionDays`, …) rendered into the API
  Deployment.
- Format: JSON Lines, one record per line, UTF-8, no pretty printing.
  Segments are named `segments/audit-<20-digit-seq>.jsonl` and are opened with
  `O_APPEND`; a record is written and `fsync`ed before the mutation proceeds.
- The active segment is never edited. Rotation seals a segment (flushes and
  `fsync`s it, updates `checkpoint.json` with its first/last sequence, record
  count and head hash) and opens the next one. There is no update/delete API
  and no log-editing UI.
- State PVC sizing: the chart default is **64 MiB shared with every other
  Naslos state file** and the audit budget defaults to 16 MiB / 8 MiB segments.
  A deployment that needs a longer trail should raise `api.sharesConfig.size`
  (for example 128 MiB or more) or add a dedicated PVC mounted at
  `/var/lib/naslos/audit`. The API also refuses mutations when free space
  drops below `AUDIT_MIN_FREE_BYTES` (default 8 MiB), so audit retention can
  never fill the shared volume and take the API down silently.
- If `api.sharesConfig.enabled=false`, the chart mounts a pod-lifetime
  `emptyDir` at `api.auditDir` (default `/var/lib/naslos/audit`) so the
  read-only-rootfs API can still start; that trail is not durable across pod
  restarts. Durable audit requires the state volume (the default).
- The audit directory is separate from the application log. Container stdout
  logs remain for operators/debugging and are not the audit trail.

### 7.2 Record shape

Every record is a canonical JSON object. Field names are stable API contract.

```json
{
  "v": 1,
  "seq": 1042,
  "id": "<record-id>",
  "ts": "2026-11-21T23:15:13.123456789Z",
  "requestId": "<request-id>",
  "prev": "sha256:<hex>",
  "hash": "sha256:<hex>",
  "actor": {
    "kind": "user",
    "id": null,
    "name": "<username>",
    "role": "operator",
    "groups": ["naslos_users", "naslos_operators"],
    "auth": "authelia"
  },
  "source": {
    "method": "POST",
    "path": "/api/shares",
    "route": "/api/shares",
    "peer": "<peer-address>",
    "client": null,
    "userAgent": "<truncated>"
  },
  "action": {
    "name": "share.create",
    "target": "<share-name>",
    "phase": "begin",
    "params": {}
  },
  "outcome": {
    "state": "attempted",
    "httpStatus": null,
    "errorCode": null,
    "error": null,
    "durationMs": null
  },
  "correlation": {
    "mcpCallId": null,
    "jobId": null,
    "operationId": null
  }
}
```

| Field | Meaning |
| --- | --- |
| `v` | Record schema version (starts at 1) |
| `seq` | Monotonic sequence number across the whole chain; never reused |
| `id` | Unique record id (ULID/UUIDv7-class, unguessable enough for correlation) |
| `ts` | UTC RFC 3339 with nanosecond precision |
| `requestId` | Validated or generated request id; also echoed as `X-Request-ID` |
| `prev` | Hash of the previous record; all-zero genesis for the first retained record |
| `hash` | `sha256` over the canonical record with `hash` omitted |
| `actor.kind` | `user`, `mcp`, `system`, `peer` |
| `actor.id` | MCP token id (stable even after rename); omitted for users/system/peer |
| `actor.name` | Username for users; token name for MCP; component/job for system; peer name for peers |
| `actor.role` | Effective role for users; token scope for MCP; omitted for system/peer |
| `actor.auth` | `authelia`, `mcp-token`, `system`, `buddy-key` |
| `source.method`/`path`/`route` | HTTP method, concrete path and route template; `route` makes aggregation safe |
| `source.peer` | Peer address seen by the API (the proxy address unless a trusted client-IP header is configured) |
| `source.client` | Original client address only if the proxy is configured to overwrite and the API is configured to trust it; otherwise `null` |
| `source.userAgent` | Truncated user agent; no cookies or other headers |
| `action.name` | Stable dotted action name (`share.create`, `user.password`, `system.reboot`, …) |
| `action.target` | The resolved target (share/dataset/app/VM/user/pool name); never a secret |
| `action.phase` | `begin` or `end`; the pair shares the `requestId` and the action/correlation fields |
| `action.params` | Only allow-listed, non-secret scalars for the action; usually empty |
| `outcome.state` | `attempted`, `succeeded`, `failed`, `denied` |
| `outcome.httpStatus` | Handler/refusal HTTP status |
| `outcome.errorCode` | Stable sanitized code; no stack traces or secrets |
| `outcome.error` | Sanitized message (bounded length) |
| `outcome.durationMs` | End-record duration |
| `correlation.*` | MCP call id, async job id, system operation id where applicable |

`begin` is written before the mutation and `end` after it. The chain includes
both, so a crash between them still leaves evidence of the attempt.

### 7.3 What is audited

| Class | Examples | Record |
| --- | --- | --- |
| Every unsafe `/api` request that reaches a handler | POST/PUT/PATCH/DELETE on shares, users, pools, datasets, apps, VMs, domains, DDNS, network, system, MCP settings, AI model connections (save/delete/test; never keys or prompts) | begin + end, including 4xx/5xx outcomes |
| Authorization denials with a known actor | operator calls an admin route; read-only calls a mutation | begin + `denied` end |
| File browser mutations | mkdir, rename, move, copy, delete, trash restore/empty, upload begin/commit/cancel, job cancel | begin + end; upload chunks (PUT `/api/files/upload/{sessionId}/chunk`) are deliberately not audited individually |
| Share-link management | `POST /api/share-links` (create), `DELETE /api/share-links/{id}` (revoke) | begin + end (`share-links.create`, `share-links.delete`); target is the link id, never the URL/token; audit unavailable refuses creation fail-closed; the unauthenticated `/s/*` listener is not an `/api` mutation and never records tokens |
| Search and cited Ask | `POST /api/search`, `POST /api/search/ask` | generic begin + end (`search.create`, `search.ask.create`); Ask also records explicit `search.ask.question` with dataset GUID/name, provider, connection id, model and scope, reusing the route audit's requestId, route template, peer and userAgent so it correlates with the route record and `X-Request-ID`. Never records question text, answer text, history, passages/snippets or provider bodies. Audit unavailable refuses Ask fail-closed before retrieval/provider calls; `/api/search` is an unsafe `POST` under the generic fail-closed gate |
| Terminal and console sessions | `/api/ws/exec`, `/api/ws/vm/{name}/vnc` | open and close; target namespace/pod/VM; no keystrokes or frames |
| Buddy peer mutations | enroll, chunk/manifest PUT, prune | actor `peer` with the peer key fingerprint |
| Background mutations | scheduled snapshot/scrub/SMART, replication/cloud sync, DDNS reconcile changes, certificate issue/renew, Buddy scheduled sends, network watchdog revert, system upgrade/reboot steps | actor `system:<component>`, `jobId`/`operationId` correlation |
| Security-relevant reads | audit read/verify/export, config export | begin + end (the audit viewer is itself audited) |

Not audited durably:

- `/api/health`, `/api/ready`, dashboard, metrics and ordinary safe reads
  (they would flood the log without adding accountability).
- Unauthenticated 401s. They have no actor and are trivially flappable; they
  remain in structured logs/metrics and are rate-limited by the proxy.
- Request or response bodies, MCP arguments, cookies, authorization headers,
  passwords, hashes, tokens, private keys and secret values (see §7.5).

### 7.4 Actor, source, time, outcome and correlation

- **Actor**: derive from the same trusted `UserInfo` the handlers see. MCP
  records the token id/name and scope (never the token or its hash). System
  jobs record the component and job id. Buddy peers record the peer name and
  public-key fingerprint.
- **Source**: method, concrete path, route template, peer address, an optional
  trusted client address, and a truncated user agent. The proxy secret and
  `Remote-*` values are never recorded.
- **Timestamp**: server UTC clock at begin/end, RFC 3339 nanoseconds. If the
  clock jumps backwards, `seq` remains monotonic and `ts` is recorded as
  observed; verification never assumes time ordering.
- **Outcome**: begin is `attempted`; end is `succeeded`, `failed` or `denied`
  with the HTTP status and a sanitized error. A crash between begin and end
  leaves `attempted` as the last record, which is intentional evidence.
- **Request correlation**: accept `X-Request-ID` for correlation only if it
  matches `[A-Za-z0-9._:-]{1,128}`; otherwise generate one. It is never used
  for authorization. Echo it on every API response (including errors) and
  share it with the structured log span. For
  MCP, also record a generated `mcpCallId` plus the token id; JSON-RPC ids are
  client-controlled and are not trusted as the audit key. For async work, the
  job id/operation id is the correlation id.
- **Client IP**: the API currently sees the proxy's peer address. Recording a
  client address requires the proxy to overwrite `X-Forwarded-For` (or an
  equivalent header) and the API to trust it only from the proxy CIDR with the
  secret. Until that is configured, `client` is `null`; the design must not
  pretend a spoofable header is trustworthy.

### 7.5 Redaction

- Never record request/response bodies, MCP arguments, query strings or
  headers wholesale. Record only the route template plus an allow-listed
  `action.target` and scalar params.
- A recursive redactor applies to any structured value that is copied into
  `action.params`: keys matching `password`, `passphrase`, `secret`, `token`,
  `key`, `credential`, `authorization`, `cookie`, `hash`, `private`, `seed`,
  `kek`, `dek` are replaced with `<redacted>`.
- Explicitly forbidden values: LDAP/SMB passwords and NT hashes, TOTP/WebAuthn
  secrets, proxy secret, MCP bearer tokens and their hashes, Buddy KEKs/DEKs
  and private keys, TLS private keys, DDNS/cloud/SMTP/webhook credentials,
  dataset encryption keys/passphrases, config-export contents.
- Error messages are sanitized and bounded; no stack traces, command lines or
  upstream response bodies in the audit record.
- Tests seed canary strings into every secret-bearing path and assert they are
  absent from the serialized log and the audit query responses.

### 7.6 Tamper evidence

- The hash chain is the baseline: `hash = sha256(canonical(record without
  hash))` and `prev` is the previous record's hash. Editing, reordering,
  deleting or inserting a record breaks verification from the first retained
  record.
- `checkpoint.json` records the retained range, record count, head hash and
  the head hashes of pruned segments (`prunedHeads`). It is written **before**
  each record becomes visible, so verification can detect a missing/tampered
  checkpoint, a truncated or rolled-back tail, an unanchored tail, or a
  different head hash. On startup the API verifies the retained chain; an
  admin-only `GET /api/audit/verify` repeats the check on demand. The first
  retained record's `prev` must be genesis or one of those anchors, which is
  how pruning preserves a verifiable chain.
- A plain hash chain cannot stop a writer with full volume access from
  rewriting the whole chain. Recommended hardening: an HMAC key mounted from a
  Kubernetes Secret **outside** the state volume (`AUDIT_HMAC_KEY_FILE`), or a
  periodic checkpoint copied off-box. The design records the residual risk
  explicitly rather than claiming cryptographic immutability.
- Verification failure marks the subsystem degraded, raises an alert and
  refuses further mutations (§7.8). It never truncates or "repairs" the log
  automatically.
- Recovery after tamper/corruption is an explicit admin action: preserve the
  files, export what verifies, then start a new chain with an
  `audit.recovery` record that records the reason and the last verified
  sequence/hash. Old files are archived, not deleted.

### 7.7 Retention and size bounds

- Defaults: `AUDIT_RETENTION_DAYS=90`, `AUDIT_MAX_BYTES=16777216` (16 MiB),
  `AUDIT_SEGMENT_BYTES=8388608` (8 MiB), `AUDIT_MIN_FREE_BYTES=8388608`.
  The byte budget must stay below the provisioned state volume so pruning can
  run before the volume is full; raise it only together with the volume
  (see §7.1).
- When the age or byte bound is exceeded, delete the **oldest sealed**
  segment(s) only. Never delete the active segment, the newest sealed
  segment, or the checkpoint. Write an `audit.retention.prune` record to the
  active segment listing the pruned segments and their head hashes, so the
  surviving chain has a verifiable bridge.
- The state volume is shared. The audit budget must be enforced by the audit
  subsystem, not by filling the volume and taking down the API. If the volume
  is full despite pruning, mutations fail closed (§7.8); no emergency
  truncation.
- Admin export is available before pruning (`GET /api/audit/export`), and the
  retention action is audited.

### 7.8 Failure semantics

The hard rule: **an audit write failure must not silently allow a mutation.**

1. `audit_begin` writes and `fsync`s the begin record **before** the handler
   runs. If that write fails (ENOSPC, EIO, read-only volume, verification
   failure), the API returns `503` with an `audit unavailable` error and the
   handler is **not** invoked. No mutation happens without a durable attempt
   record.
2. The handler runs only after the begin record is durable.
3. `audit_end` writes and `fsync`s the end record. If it fails, the outcome is
   no longer silently trusted: the API marks audit degraded, raises an alert,
   refuses **all subsequent mutations** until repaired, and returns an
   explicit `audit_write_failed` error stating that the action may have been
   applied. It must not return a success response with an unaudited outcome.
4. While degraded, reads keep working; every unsafe method is refused with
   `503`. `/api/ready` reports the audit state (for example
   `{"status":"ok","ldap":"up","audit":"degraded"}`), and the existing ntfy
   alerting path is used for the transition.
5. Missing/unwritable audit storage at startup is a fatal configuration error
   for the API (fail closed), the same posture as a missing proxy secret.
   A development-only ephemeral sink, if ever added, must be explicit
   (environment name, startup log, `/api/ready` reporting) and must not be
   reachable in a chart-rendered install.
6. Logging the failure must not leak the failing mutation's secrets; audit
   errors record only the operation name, target and sanitized error.

### 7.9 Audit access API (implemented)

- `GET /api/audit` — admin-only, owner-gated (SEC-10), bounded
  (`from`, `to`, `actor`, `action`, `outcome`, `limit`); returns records, never
  deleted/pending secrets.
- `GET /api/audit/verify` — admin-only; verifies the retained chain and
  returns `{ok, firstSeq, lastSeq, firstHash, lastHash, records, errors}`.
- `GET /api/audit/export` — admin-only JSONL export for a time range; the
  export itself is audited. It defaults to and accepts up to 50 000 records,
  independent of the 1 000-record query cap.
- No `PUT`/`PATCH`/`DELETE`; there is no API to edit or purge the log. The
  UI viewer is still `[OPEN]` (Phase 5); the API is complete.

## 8. Testing plan

Unit/contract (Rust, shipped):

| Test | Verifies |
| --- | --- |
| `role_precedence_is_admin_operator_readonly`, `role_mapping_ignores_untrusted_identity_sources`, `naslos_users_stays_baseline` | mapping, case-insensitivity, admin superset, unknown group → baseline (FR-RBAC-01/02) |
| `every_route_declares_a_minimum_role`, `user_routes_are_baseline_and_owner_routes_are_admin`, `literal_routes_win_over_parameterized_patterns` | route inventory has no unclassified `(method, path)`; safe-method floors; Phase 2 admin bucket (FR-RBAC-04) |
| `file_routes_are_baseline_and_actions_are_stable`, `files_upload_chunk_is_the_only_extra_binary_body_exemption`, `file_api` tests (`mcp_tokens_are_refused_on_file_routes`, `degraded_audit_refuses_file_mutations_fail_closed`, ...) | `/api/files/*` baseline classification, stable action names, MCP refusal, binary body exemption scope, audit fail-closed (FR-FILE-08/11/17) |
| `unclassified_route_falls_into_the_admin_bucket`, `role_hierarchy_is_monotonic` | deny-by-default and monotonic hierarchy (FR-RBAC-03/04/10) |
| `operator_and_readonly_groups_are_denied_on_owner_routes`, `every_owner_route_is_403_for_non_admins` | owner-only surfaces and the Phase 2 method floor (FR-RBAC-05/06) |
| `admin_requests_are_not_blocked_by_the_auth_layers` | existing admins keep full access (FR-RBAC-08) |
| `forged_identity_cannot_bypass_the_public_auth_layers`, `internal_router_answers_with_a_synthetic_identity_and_hides_public_routes` | forged identities still fail the proxy/role gates; internal router not listener-mounted (FR-RBAC-03/07) |
| `record_shape_and_chain` | canonical JSON, field contract, begin/end pairing (FR-AUD-02) |
| `chain_detects_edited_and_deleted_records`, `truncating_the_active_tail_fails_verification`, `a_missing_checkpoint_fails_verification` | edited/deleted/truncated records and a missing checkpoint fail verification (FR-AUD-06) |
| `degraded_log_refuses_begin`, `audit_begin_failure_refuses_the_mutation_without_a_record`, `audit_end_failure_degrades_and_reports_may_have_applied`, `audit_records_a_mutation_and_refuses_after_degrade`, `mcp_mutations_fail_closed_when_audit_is_degraded` | degraded/failed audit → 503, handler not called or "may have applied"; follow-ups refused (FR-AUD-08) |
| `denied_mutations_are_audited_with_the_actor` | role denial is recorded with the actor and `outcome: denied` (FR-AUD-03) |
| `server::search::tests::search_validation_rate_limit_and_mcp_refusal`, `server::search::tests::ask_has_its_own_per_user_rate_limit`, `server::search::tests::ask_streams_cited_answer_with_untrusted_passages_and_metadata_audit`, `server::search::tests::cloud_embedding_and_answer_require_matching_consent` | search/Ask baseline classification, per-user rate limits, cloud consent refusal, audit correlation (requestId/peer/userAgent) and audit of question metadata (dataset/provider) without question/answer/history/passage text (FR-RAG-06/17/19/20) |
| `redacts_canary_secrets_in_params`, `request_ids_are_echoed_and_audit_redacts_the_request_surface`, `mcp_read_calls_are_audited_without_arguments`, `refused_mcp_calls_are_audited_without_arguments`, `save_delete_and_test_actions_are_audited_without_keys`, `mcp_tokens_are_refused_on_ai_routes` | redaction/allow-list, no bodies/query/headers/arguments; refused MCP calls are recorded; AI save/delete/test actions are audited without keys (FR-AUD-05/10, FR-RAG-02/20) |
| `retention_prunes_only_sealed_segments_and_records_it`, `the_export_limit_honours_the_documented_maximum`, `export_returns_more_than_the_query_limit` | retention/size bound and the documented 50 000-record export cap (FR-AUD-07/09) |
| `request_ids_are_validated`, `request_id_is_echoed_on_public_and_unauthenticated_responses` | request correlation validation and echo on every response (FR-AUD-04) |
| `survives_restart_and_appends` | no truncation on restart (FR-AUD-01) |
| `audit_routes_are_admin_only_and_the_read_is_audited` | audit access control and self-audit (FR-AUD-09) |

Playwright (future, Phase 5):

| Test | Verifies |
| --- | --- |
| `rbac.spec.ts` | admin sees every control; operator sees operational controls but no identity/credential/security controls; read-only sees no mutation controls; forced API calls return 403 (FR-RBAC-06/09) |
| `audit.spec.ts` | admin can view/filter/verify; operator/read-only get 403; records show actor/action/outcome; no canary secret appears (FR-AUD-05/09) |

Live drill (on a disposable test instance, after the Phase 3 auth change):

1. Create the new groups and assign one user per role; verify admin, operator,
   read-only and baseline logins and 403/200 behavior for representative
   routes.
2. Confirm an operator cannot create/delete users, read MCP tokens, change
   domains, reboot or destroy a pool; confirm admin still can.
3. Verify the 2FA policy applies to operators and that removing a group
   revokes access on the next request.
4. Perform a mutation, restart the API, verify the log appends without
   truncation and `verify` stays green.
5. Tamper with a copied log in a scratch directory; verify detection and the
   mutation-refusal/degraded behavior.
6. Simulate a full audit volume in a scratch instance; verify mutations return
   503 and reads still work.

## 9. Open decisions

Resolved in this pass:

- **Audit query parameters**: `from`, `to` (RFC 3339), `actor` (actor name),
  `action` (stable dotted action name), `outcome` (`attempted`/`succeeded`/
  `failed`/`denied`) and `limit` (default 100, max 1000; export max 50 000).
- **Audit storage sizing**: the state PVC default stays 64 MiB, the audit
  budget is 16 MiB, and `AUDIT_MIN_FREE_BYTES` (8 MiB) refuses mutations before
  the shared volume fills. Raising `api.sharesConfig.size` remains a
  deployment choice.
- **Retention bridge**: `checkpoint.json` keeps the pruned segment head
  hashes; a prune record in the active segment is the human-readable audit of
  what was removed.

Still open (deferred, not silently accepted):

- Whether operator may delete a VM or uninstall an app (workload-scoped but
  data-destroying). Recommendation: keep both admin; expose a scoped
  “delete workload” action later with `confirm` and audit if operators need
  it.
- Whether read-only requires 2FA or only one-factor (FR-RBAC-09).
- Whether the new groups are created by the bootstrap job or by an admin
  after install. Recommendation: bootstrap them empty so membership can be
  assigned immediately.
- Audit HMAC key custody and off-box checkpoint copies (FR-AUD-06 SHOULD).
- `/api/auth/me` `role` shape (recommendation: additive string plus the raw
  `groups`).

## 10. Remaining work

- **Phase 3** — create the two groups, extend Authelia `users_filter` and the
  2FA subject list, add `role` to `/api/auth/me`, and correct the
  `naslos_users` UI label.
- **Phase 4** — lower `ROUTES` entries from admin to operator/read-only per
  §3.2/§4, one family per change, with contract tests and docs. The MCP
  registry level and the synthetic scope role already prevent a `write` token
  from reaching an owner-only tool; Phase 4 adds the route-minimum comparison
  for the routes it delegates (FR-RBAC-07).
- **Phase 5** — role-aware UI controls and the audit viewer.
- **Audit coverage** — terminal session open/close is implemented in
  `server/ws.rs` through `audit::SessionAudit` (refuse the upgrade with 503
  when the log is degraded); VNC (WP-03) and Buddy peer mutations (WP-06)
  must call the same helper, and background/system job actors remain
  (FR-AUD-03/10).
- **Residual risk — shared agent bearer token (R-029)** — the agent
  DaemonSet still authenticates the API with one shared bearer token in a
  Secret; it is not per-caller and cannot be revoked for one compromised
  component. Recommended follow-up: mTLS or projected, rotated credentials
  (design task, not a quick fix). This is documented here rather than
  silently changed.
- **Residual risk — accepted: `get`/`patch` on the Cilium DaemonSet** — the
  `naslos-api-cilium-restart` namespaced `Role`/`RoleBinding` in `kube-system`
  (`charts/naslos/templates/rbac-apps.yaml`) grants the API `get` and `patch` on
  the single `apps/v1` `DaemonSet` named `cilium` in `kube-system`. FR-NET uses
  it after an MTU change so Cilium re-detects the interface MTU. RBAC cannot
  narrow the verb below `patch` for a restart-style rollout, and a `patch` on
  that DaemonSet lets a compromised API change the CNI pod template or
  configuration (a node networking impact) — but it grants no create/delete
  and no other cluster-wide write. This is an **explicitly accepted risk for
  1.0**, in the same category as the accepted `nodes/proxy` read grant in
  [monitoring.md](monitoring.md): the API is already owner-gated and holds the
  platform-admin Talos config, so the grant does not add a new trust boundary.
  Revisit if the API's credential model is split or a dedicated network agent
  is introduced.

### 10.1 Reusable audit helper (WP-03 / WP-06)

`rust/api/src/audit.rs` exports the session helper:

```rust
pub struct SessionAudit { /* pending */ }
impl SessionAudit {
    pub async fn begin(state: &Arc<AppState>, pending: Pending) -> Result<Self, String>;
    pub async fn finish(&self, state: &Arc<AppState>, status: u16);
}
// Pending::session(user, kind, method, route, target)
```

`begin` returns `Err` when the durable begin cannot be written: the caller
must refuse the upgrade/stream with `503` and must not open the session.
`finish` writes the end record and degrades + alerts if that fails. Use
`status = 101` for an upgraded WebSocket. Role-denied safe methods are
recorded by `require_role` via `audit::record_role_denied`; do not add a
duplicate record in a handler.

## 11. References

- [spec.md §2.2](spec.md) — SEC-3/SEC-10 trust boundaries.
- [spec.md §3.14](spec.md) — existing MCP scopes and call audit.
- [identity-sso.md](identity-sso.md) — Authelia/OpenLDAP groups and 2FA rules.
- [api.md](api.md) — current route tables.
- [terminal.md](terminal.md) — why the exec surface stays admin-only.
- [mcp.md](mcp.md) — token scopes and the `confirm` rule.
