# AGENTS.md

Instructions for AI agents (and humans in a hurry) working in the Naslos repo.
This file is the stable operating manual: commands, workflow, and conventions.
For **current state** — what is deployed, what is open, live drill results — read
[`AI_Handoff.md`](AI_Handoff.md). Normative requirements are in
[`docs/spec.md`](docs/spec.md).

## What this is

A single-node NAS appliance on Talos Linux (Kubernetes) with a web UI: ZFS
pools/datasets, SMB + NFS shares with LDAP identities, a dashboard, web
terminal, app catalog, dynamic DNS, ACME certificates, and zero-knowledge peer
backups ("Buddy").

## Layout

| Path | What it is |
| --- | --- |
| `rust/agent/` | Privileged, host-networked DaemonSet: the only thing that runs `zpool`/`zfs`/`wipefs` (Rust crate `naslos-agent`) |
| `rust/api/` | Rust API (crate `naslos-api`) — the deployed API server, plus the `buddyctl` and `buddy-receiver` binaries |
| `rust/files/` | Privileged file broker (crate `naslos-files`, image `files/Dockerfile`): per-identity workers, `.naslos/` state, extractor sidecar/index; plus `rust/identity/` shared LDAP helpers |
| `ui/` | Svelte 5 (legacy syntax) + TypeScript + Tailwind, built with adapter-static, served by unprivileged nginx |
| `charts/naslos/` | The Helm chart: api, ui, agent, vmd, files, samba, nfs, terminal, openldap, Traefik + Authelia (+ optional cert-manager) |
| `openldap/ samba/ nfs/ terminal/ vmd/ files/` | Per-service images and config templates |
| `docs/` | Per-topic reference (`spec.md`, `api.md`, `dynamic-dns.md`, `deployment.md`, `operations.md`, …) |
| `.kilo/command/`, `.kilo/agent/` | Kilo project commands and agents (do not use `.kilocode/` or `.opencode/`) |

## Commands

There are **no `make test` / `make lint` targets** — run the gates directly.

```bash
# Rust agent (workspace root is rust/)
cd rust && cargo build --release -p naslos-agent && cargo test -p naslos-agent

# Rust API (deployed)
cd rust && cargo build --release -p naslos-api && cargo test -p naslos-api
# UI type-check + build
cd ui && npm run check && npm run build

# Chart
helm lint charts/naslos -f charts/naslos/values.yaml -f charts/naslos/values-vm.yaml
helm lint charts/naslos -f charts/naslos/values.yaml -f charts/naslos/values-installer.yaml

# Install pack for the desktop installer (FR-INSTALL; docs/installer-contract.md)
make install-pack

# Full sweep (Rust + UI + other checks)
sh scripts/audit.sh
```

Playwright e2e runs against the **live production node** at `https://naslos.local` and needs
the gitignored `ui/.env.playwright.local` (admin password + TOTP secret). Run the
local binary, not a bare `npx playwright` (npx can resolve a different global
Playwright and fail with "did not expect test.describe() to be called here"):

```bash
cd ui && ./node_modules/.bin/playwright test                 # whole suite
cd ui && ./node_modules/.bin/playwright test tests/domains.spec.ts
```

The suite logs into Authelia once (`tests/auth.setup.ts`) and reuses the session
via `storageState`; a target that does not challenge is an error. Fully mocked
UI specs (files, search, AI settings/indexing, Easy mode, etc.) run against a
local preview with `cd ui && npm run test:mocked`; they skip in a bare live run.

## Workflow

- **Always commit and push your work** — never leave uncommitted changes at the
  end of a session.
- **Never push to `master`** without explicit user approval. Work on a branch
  (e.g. `feature/…`, `fix/…`, `chore/…`) and open a PR against `master`. Fetch
  first; `origin/master` may be ahead of a stale local `master`.
- Commit messages follow Conventional Commits (`feat(scope): …`,
  `fix(scope): …`, `docs(scope): …`, `chore(scope): …`).
- **Never put production node identifiers in a PR or commit.** PR titles,
  bodies and review comments, commit messages, and issues MUST NOT contain the
  node's URL or domains (`naslos.local`, public app domains) or its IP addresses
  (e.g. `192.168.1.38`, `192.168.1.117`). Refer to "the production node" or use
  a placeholder; real host/IP values stay in the private handoff or local
  config.
- Only commit/push/create PRs when the work is complete and verified. Never
  force-push, skip hooks, or amend a failed commit — add a new commit.
- **Cross-repo installer order**: the desktop installer lives in
  `AessemOps/Naslos-Installer` and embeds the newest semantic `vX.Y.Z` install
  pack. Land the Naslos-Linux pack + `docs/installer-contract.md` changes first
  (release a `vX.Y.Z` pack), then the installer work that consumes them; the
  `release` workflow dispatches the installer to rebuild against the new
  pack. A change to any interface in the contract doc must update the installer
  in the same release.
- **Naslos-Linux and Naslos-Installer release versions MUST stay identical.**
  A `vX.Y.Z` release here MUST correspond to the installer's
  `naslos-vX.Y.Z` release, and the installer app/engine version MUST be the
  same `X.Y.Z`; never publish an installer-only patch (for example an installer
  `v0.2.3` while Naslos is `0.2.2`). If the installer engine/UI needs a fix,
  bump the Naslos patch version, release the `vX.Y.Z` pack, and rebuild the
  installer at that same version. The release/installer workflows MUST reject
  a version mismatch rather than publishing it.
- **Never push a throwaway strict-semver tag.** `Naslos-Installer` resolves the
  newest `v^[0-9]+\.[0-9]+\.[0-9]+$` tag, so any `vX.Y.Z` tag (even a scratch
  one) becomes the release the installer picks up. Test via Actions → `release`
  → Run workflow with `publish=false` (dry run).

## Continuous integration & releases

- `.github/workflows/ci.yml` — on `pull_request`, `push` to `master` and
  `workflow_dispatch`: `audit` (the full `bash scripts/audit.sh` sweep with
  `helm`, PyYAML and the UI deps; `gitleaks` is a separate job, not inside
  `audit`), `gitleaks` (the MIT CLI, working tree + history), `images-build`
  (no-push Docker build of all 10 CI images: 9 chart images plus the standalone
  `buddy-receiver`) and `pack` (`make install-pack` +
  checksum).
- `.github/workflows/release.yml` — on a `vX.Y.Z` tag: `guard` (the tag must
  equal `Chart.yaml` `version`/`appVersion` and `ui/package.json` `version`, and
  every image tag in `values.yaml`/`values-installer.yaml` must match
  `appVersion`, via `scripts/check-release-version.sh`) → build + push all 10
  images (9 chart images plus `buddy-receiver`) to `ghcr.io/aessemops/naslos-*`
  (linux/amd64) → build the install pack with every chart image pinned by
  digest (FR-INSTALL-13) → attach the pack to
  the release → dispatch `Naslos-Installer`. Bump the version fields and image
  tags in the release commit or `guard` fails.
- Release prerequisites (operator, documented in `docs/deployment.md`): the
  `INSTALLER_DISPATCH_TOKEN` secret (the dispatch is skipped without it) and the
  GHCR packages made **public** (the provisioned node has no `imagePullSecret`).
- `.github/image-matrix.json` is the single source for all 10 image build
  contexts (9 chart images plus `buddy-receiver`): both workflows read it, so
  add/remove an image there. A
  `publish=false` dry run pushes only `:sha-<commit>`, never the mutable
  `:<version>` tag; a failed `vX.Y.Z` run leaves a packless tag, so delete the
  tag before retrying.
- `scripts/audit.sh` is the single local gate before pushing; missing tools are
  skipped, so install `gitleaks` for a complete run.

## Conventions

- **Spec rule**: a change that alters a MUST in `docs/spec.md` updates the spec
  *and* its test in the same change; unimplemented MUSTs are marked `[OPEN]`.
- **Credits rule**: `CREDITS.md` is always kept current. A change that
  ports/adapts code or config from another project adds a provenance header to
  the ported file; a change to a direct dependency (`rust/api/Cargo.toml`,
  `rust/agent/Cargo.toml`,
  `ui/package.json`, `charts/naslos/Chart.yaml`, or a Dockerfile base image)
  updates `CREDITS.md` **in the same change** and bumps its `Last reviewed`
  line.
- **Found a defect while drilling?** Fix it in the same branch with a test, and
  record it where the next session will read it (handoff/plan).
- **Every fix must be in a fresh install.** A fix belongs in the declarative
  install path — the `Makefile` (targets/prerequisites), `charts/naslos/`
  (`values.yaml`, the node overlay `values-vm.yaml` and the installer overlay
  `values-installer.yaml`), or
  `scripts/deploy-vm.sh` — and in the images built at install time, never only
  in the live cluster. A change applied with a one-off `kubectl`, a live `helm
  --set`, or a manual `helm upgrade` is **incomplete**: wire it into the
  chart/Makefile/values and bump the image tag so `make install-vm` on a clean
  node reproduces it. When touching install plumbing, prove it with a dry run
  (`make -n install-vm`) and `helm template`/`helm lint`; a fix that needs
  operator-only config (credentials, external API rights) must be documented as
  such so the install gap is explicit.
- **Tests before hand-off**: `cargo fmt/clippy/test` for the workspace,
  `npm run check`, `helm lint`, the Playwright suite for UI/API changes, and a
  live drill for anything touching the node (shares, LDAP, ZFS, backups).
- **Docs rule**: `AI_Handoff.md` and the per-topic `docs/` (`spec.md`, `api.md`,
  `deployment.md`, `operations.md`, `installer-contract.md`, …) are always kept
  up to date. A change that
  alters behavior, an endpoint, a config key or env var, the chart/install path,
  or the deployed state updates every affected doc **in the same change** — a doc
  that no longer matches the code makes the change incomplete. `AI_Handoff.md`
  stays the ~1-page "deployed right now" page (image tags, helm revision, open
  PRs, live-drill results); new session narratives belong in `docs/archive/`, not
  there. When a session ends, the handoff reflects what is actually deployed —
  never stale tags or revisions.
- **README rule**: [`README.md`](README.md) is always kept up to date. A change
  that alters what the project is, the feature list, the repo layout, the setup
  commands, or the install/deploy path updates the README **in the same change**.
- Third-party attribution lives in [`CREDITS.md`](CREDITS.md).

## Deploying to the production node

- The production instance is the bare-metal node `talos-zgr-9yg` at
  `192.168.1.38` (the old `192.168.1.117` VM is powered off). The
  `bootstrap/vm/*`, `values-vm.yaml`, `install-vm` and `deploy-vm.sh` names are
  historical paths for this single node, not a VM; they point at `.38`.
- **Images come only from public GHCR** (`ghcr.io/aessemops/naslos-*`); the old
  private registry `192.168.1.2:30095` is retired and must not be referenced or
  pushed to. Released packs pull digest-pinned GHCR images. If you must override
  a tag locally, still bump the suffix: the chart pulls with `IfNotPresent`, so
  a retag alone can keep running old code.
- `make install-vm` renders `-f values.yaml -f values-vm.yaml` (it is **not**
  `--reuse-values`) and now also installs its prerequisites first: `crds`,
  `cert-manager`, and `cert-manager-webhook-ovh`.
- OVH certificates need cert-manager **and** the `cert-manager-webhook-ovh`
  webhook (OVH is not a cert-manager built-in solver). They install as separate
  releases in the `cert-manager` namespace — deliberately outside the `naslos`
  default-deny network policies. The provider's `webhook.groupName`
  (`ovh.naslos.local`) must match `OVH_WEBHOOK_GROUP` in the Makefile. The OVH
  API token must grant `GET/POST/PUT/DELETE /domain/zone/<zone>/*` (the
  `/status`, `/record` and `/refresh` subpaths).
- Verify after deploy: `kubectl -n naslos rollout status deploy/naslos-api`,
  `curl -sk https://naslos.local/api/health`, and the relevant Playwright spec.
- Record the new tags and revision in `AI_Handoff.md` → "Production instance".

## Environment facts

- Production node: bare-metal `talos-zgr-9yg` at `192.168.1.38` (Talos v1.15.0
  after the 0.9.1 rollout, k8s v1.37.0; the 0.7.90 deploy actually ran
  v1.14.7 with the ZFS-only schematic); the old `192.168.1.117` VM is powered off. UI
  `https://naslos.local` (the only listener; no NodePort), images from public
  GHCR only (the old private registry `192.168.1.2:30095` is retired),
  `TALOSCONFIG=bootstrap/vm/talosconfig` (historical path, endpoint `.38`).
- Namespaces: `naslos` (authenticated services), `naslos-privileged`
  (agent/samba/nfs/terminal), the shared app namespaces `naslos-apps` (PSA
  baseline) and `naslos-apps-priv` (privileged), the per-app pools
  `naslos-app-1..32` (baseline) and `naslos-app-p1..4` (privileged), and
  `cert-manager`.
- Auth is Authelia forwardAuth only (`/authelia`, 2FA for `naslos_admins`); the
  UI signs out by `POST /authelia/api/logout`. There is no unauthenticated
  posture or bypass.
- The API is owner-gated and restricted to the proxy/pod CIDR; query it from a
  trusted pod (e.g. `kubectl -n naslos-privileged exec deploy/naslos-terminal`)
  with `Remote-User`, `Remote-Groups`, and `X-Naslos-Proxy-Secret`, not from the
  workstation.
- Read [`AI_Handoff.md`](AI_Handoff.md) → "Operational gotchas" before drilling;
  it lists the hard-won traps (mount propagation, PSA, egress, `--reuse-values`,
  image tags).

## Parallel work
- For independent work packages, spawn one Agent Manager worktree session per package
  (agent_manager mode=worktree, branchName=<wp-branch>, baseBranch=master, a self-contained prompt each).
- Packages that edit the same files run in sequence, not in parallel.
- Each session commits only to its own branch and opens a PR. Never use git stash.
- Use `agent_manager action=list` to monitor and `action=prompt` to send follow-ups.
- Use `task` subagents (explore/general) for read-only research.
- `.kilo/setup-script` (local, gitignored) prepares each new worktree; see the workspace `AGENTS.md`.
