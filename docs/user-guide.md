# Naslos user manual

This is the practical guide for the person who runs a Naslos box: installing it
with the desktop installer, going through the first-time setup wizard, using
the household pages, replacing a failed disk, unlocking encrypted data after a
reboot, reaching the NAS from outside your home with NetBird, and recovering
from a lockout or a lost node.

It is written for an **installer-provisioned node** where everything is done
from the browser. The engineering reference lives in the rest of
[`docs/`](README.md); each chapter links to the detailed document for the
underlying behaviour.

Placeholders in this manual:

| Placeholder | Means |
| --- | --- |
| `<domain>` | the node's web domain, for example `nas.example.com` or the local name chosen at install |
| `<node-ip>` | the node's address on your home LAN, for example `192.0.2.10` |
| `<netbird-ip>` | the node's NetBird overlay address, for example `100.64.0.10` |
| `<uid>` | a Naslos username, for example `admin` |

Never paste a real setup key, private key or password into a document or a
file you plan to share.

## Getting started

### Install with the desktop installer

The recommended path is the desktop installer from the
[Naslos-Installer releases](https://github.com/AessemOps/Naslos-Installer/releases).
The installer and this repo agree on the install pack format and the stable
interfaces in [`installer-contract.md`](installer-contract.md); the
build-from-source and Helm paths are in
[`deployment.md`](deployment.md#desktop-installer-install-pack).

1. Boot the target machine from the Talos ISO built from the Naslos schematic
   (ZFS + NetBird extensions; the pinned ISO and checksum are shown by the
   installer and recorded in the install pack).
2. Run the installer, point it at the node, choose the install disk, the local
   domain and the first administrator's username and password. The installer
   provisions the cluster (Cilium, local-path storage), the certificate stack,
   the Helm release and the first administrator end to end. It does **not**
   create a ZFS pool; that is the first-time setup wizard's job.
3. Save the **TOTP handoff** the installer shows (the QR code and the base32
   secret) for the first administrator's sign-in. The installer also writes a
   **recovery ZIP** containing `talosconfig`, the machine config, the Talos
   secrets bundle, `kubeconfig`, the schematic and ISO facts. Keep the recovery
   ZIP and the TOTP secret somewhere safe and off this node.

The installer's first-admin, TOTP and recovery-ZIP interfaces are documented in
[`installer-contract.md`](installer-contract.md) (§3, §4 and §2). The
machine-config template, certificate stack and upgrade path are in the same
document.

### First browser login

1. Open `https://<domain>/authelia` in a browser.
2. Sign in with the administrator username and password from the installer.
3. When prompted for the second factor, enter the 6-digit TOTP code from the
   authenticator you set up from the installer's handoff. Administrators are
   required to use 2FA for the whole site (`naslos_admins`).
4. If the browser warns about the certificate, the node is still using its
   generated self-signed certificate; accept the warning for a local/private
   install, or point `ingress.tls.existingSecret` at a trusted certificate (see
   [`identity-sso.md`](identity-sso.md#tls)).

Every user can change their own password and reach the 2FA registration page
from **Account** (`/account`). Account is in the **Advanced** sidebar (Overview
→ Account); Easy mode has no Account entry and Settings does not link to it, so
in Easy mode open `/account` directly in the browser. Usernames/passwords are
shared between the web interface and SMB shares, so one account works
everywhere. While setup is incomplete, non-admins see the setup-in-progress
page on every route until the administrator finishes or skips setup.

### The first-time setup wizard

On a fresh node the first administrator who signs in is redirected to `/setup`.
The wizard has ten steps: **Welcome**, **Server basics**, **Storage**,
**Folders**, **People**, **Alerts**, **Remote access**, **Backup**, **Apps** and
**Finish**.

Only one administrator completes the wizard. Other users who sign in while it
is incomplete see a **Setup in progress** page instead of the normal UI. The
wizard is resumable: every optional step after **Storage** (**Folders**,
**People**, **Alerts**, **Remote access**, **Backup** and **Apps**) can be
skipped; **Finish** is the terminal Complete step and has no Skip action.
Progress is stored by the API, and reloading the page opens the first step that
is neither done nor skipped.

#### 1. Welcome

The wizard runs a quick health check and shows four cards:

- **System** — host name and the Naslos, Talos and Kubernetes versions.
- **Storage** — free disks and their kinds, plus any pools already present.
- **Apps** — installed apps (none on a fresh node).
- **Virtual machines** — whether KVM is available and the node's RAM and
  cores.

Each card has its own loading/error state; use **Retry checks** if a check
failed. Choose **Get started** to continue.

#### 2. Server basics

Give the server a display name and set its display timezone (an IANA name such
as `Europe/Berlin` or `UTC`). The timezone seeds the default run time in the
pool schedule form and the wizard preview; Buddy, cloud, disaster-recovery and
SMART self-test schedules keep their own UTC defaults. Normal timestamps stay
in the browser's local time, the display name is stored for future use, and
Talos and stored schedules stay on UTC.

#### 3. Storage

Nothing is changed until you review the plan and apply it.

- **Import an existing pool.** If the disks already hold ZFS pools, the wizard
  lists them with their state, topology, disks and the datasets, shares, apps
  and VMs known for them. Tick **Keep existing pools untouched**, choose
  **Review import**, then **Import pool**. An import never modifies existing
  pools.
- **Let Naslos decide.** The wizard plans pools from the free whole disks. It
  groups disks by media kind (HDD vs SSD/NVMe are never mixed) and similar
  size, then asks **What matters most?**: **Most space**, **Balanced** or
  **Most protection**. Each choice shows usable bytes and how many disk
  failures it tolerates.
- **Custom.** Pick one of the same plans yourself; the disk groups are shown
  for reference.
- If a pool already exists, the step shows **Storage is already set up**. You
  can continue with the existing storage, import another pool, or explicitly
  choose **Start fresh instead**.

The review screen is titled **Almost done** and names the exact pools, usable
bytes and tolerated failures. Consent is deliberately separate:

- **Disks that will be erased.** Each data-bearing disk has its own checkbox
  labelled with its model and serial (and device). Only ticked disks are
  submitted; a disk without data has no box.
- **Keep existing pools untouched** is available when pools remain and is
  required to import without touching them.
- **Start fresh** permanently destroys the existing pools. It requires typing
  `start fresh` exactly and ticking the erase box for every data disk in the
  start-fresh plan. Existing pools are never touched without both.
- **Check drives first** (optional) runs SMART short tests before any
  create/import step; a failing or timed-out test stops the job before any
  destructive step, while a sleeping disk in standby is skipped.

Choose **Apply storage plan**, **Start fresh and apply**, or **Import pool**
according to the flow. The wizard shows the background job's ordered steps and
progress. If a disk or pool changed after planning, or the plan's consent token
expired, Naslos refreshes the plan and clears the stale ticks so you review it
again; a running job leaves your reviewed ticks in place so you can retry.

#### 4. Folders

Create ready-made household folders in one step. Choose the storage pool and
tick any of the presets:

| Preset | Default permissions | Time Machine | Keep versions |
| --- | --- | --- | --- |
| Documents | Household can read and write | off | on |
| Photos | Household can read and write | off | on |
| Media | Household can read | off | off |
| Backups | Only me | off | on |
| Time Machine | Household can read and write | on | off |

Each folder is created as one composed object: a ZFS dataset, an enabled
browseable SMB share rooted at it, a permission preset and, when **Keep
versions** is on, a daily snapshot schedule (`02:00` UTC, newest 7 kept).
Existing folders are shown as already created. This step can be skipped.

#### 5. People

Add household accounts with **Username**, **Display name**, **First name**,
**Last name**, **Email** and **Password**. Each person gets the standard
`naslos_users` group and one account for the web UI and file shares. People
already able to sign in are listed below the form. This step can be skipped;
you can add or edit users later under **Users**.

#### 6. Alerts

Choose how Naslos tells you when something needs attention: **Email** (your
SMTP relay) or **ntfy push**. Each channel has a test-send control. More
channels (webhook and syslog) and the full event list are on the
**Notifications** page after setup. This step can be skipped.

#### 7. Remote access

This is the same guided NetBird flow as the **Remote access** page: create a
NetBird account, make a one-off setup key in the `naslos` group, paste it and
choose **Connect**. It is optional and skippable; see
[Remote access (NetBird)](#remote-access-netbird) for the full policy and rescue
guide.

#### 8. Backup

Describes the two backup options — Buddy (another Naslos node) and cloud
backup (Backblaze B2, Amazon S3, Cloudflare R2 or MinIO) — and points you to
**Backup** after setup to configure them. This step can be skipped.

#### 9. Apps

Starter packs of household apps, filtered against the live catalog: only charts
that exist right now are shown, and a pack with no available app is hidden.
**Install** opens the Easy app install dialog with the catalog's recommended
settings. This step can be skipped.

#### 10. Finish

The wizard shows what was done, skipped or not set up. **Finish setup** calls
`POST /api/setup/complete` and opens the dashboard (Easy Home on a fresh
install).

#### Skipping, resuming and running setup again

- **Skip a step:** the optional steps after Storage (**Folders**, **People**,
  **Alerts**, **Remote access**, **Backup**, **Apps**) have **Skip this step**;
  **Finish** has no Skip action and is completed with **Finish setup**. A
  skipped step is remembered like a completed one.
- **Resume later:** reload `/setup` (any admin page while setup is incomplete
  redirects there); the wizard opens the first step that is still pending.
  Settings' **Run setup again** does not resume — it restarts the wizard from
  Welcome and clears step progress, as described below.
- **Skip the whole wizard:** **Skip setup** in the `/setup` header marks setup
  complete and returns to the dashboard. You can still configure storage,
  folders and the other settings from the normal pages, or run setup again.
- **Run it again:** Settings → **First-time setup** → **Run setup again**
  (admin only) calls `POST /api/setup/rerun`, resets completion and clears the
  step progress, then sends you back to `/setup` at **Welcome**. The
  `defaultMode` (Easy or Advanced) is kept. On a node that already has a pool,
  the Storage step stays in its "already set up" mode: existing pools are never
  modified unless you explicitly choose **Start fresh instead** and type the
  exact confirmation.

The full UI contract and test coverage for the wizard are in
[`easy-mode.md`](easy-mode.md#setup-wizard-setup) and
[`spec.md`](spec.md#319-easy-mode-and-first-run-setup-fr-easy).

### Easy mode and Advanced mode

There is one UI with a per-user **Easy / Advanced** toggle in the sidebar
footer. The choice is stored server-side for your account, so it follows you
between browsers. New installs default to **Easy**; a node that already has a
pool is seeded as set up in **Advanced**.

- **Easy mode** for administrators is the short household navigation:
  **Home**, **Files**, **Search**, **Folders**, **Apps**, **Remote access**,
  **Backup**, **Users** and **Settings**.
- **Advanced mode** for administrators keeps the full grouped sidebar: Overview
  (Dashboard, Files, Search, Account, Notifications), Storage (Pools, Datasets,
  Replication, Disks, Disk Health), Access (Users, Groups, Shares), Workloads
  (Apps, Virtual Machines), Networking (Domains, Dynamic DNS, Remote access)
  and System (Backups, Cloud backup, Terminal, Settings).
- **Non-admin accounts** see only **Dashboard**, **Files**, **Search** and
  **Account** in both Easy and Advanced modes. The role comes from the signed-in
  identity; the Easy/Advanced toggle still switches the admin shell.

Easy mode only hides and composes UI: the API and permissions are unchanged,
and anything not shown in Easy mode is still available in Advanced mode. The
**Settings** page links to the main configuration areas in both modes and holds
the theme toggle, the setup re-run control and the remaining areas (System,
Network, UPS, Domains & TLS, Dynamic DNS, Pools, Disks, Disk Health,
Replication, Backups, Apps, Virtual Machines, Datasets, MCP, Terminal).

## Everyday use

### Files

**Files** (`/files`) is available in both Easy and Advanced modes for every
signed-in user. It browses the datasets that account can open; a locked dataset
stays visible but cannot be entered until an administrator unlocks it.

- **Browse** with the dataset picker and the folder breadcrumb trail. Switch
  between **Table** and **Grid** views; directory pages show size, modified
  time and kind, paged folders offer **Load more** until every entry is
  reachable, and locked datasets or empty folders have explicit states.
  **Datasets**, **Folders** and **Shares** each carry a **Browse files** link
  to `/files`.
- **Select** one or more entries with the row checkboxes (the header checkbox
  selects all). With one item selected you can **Rename** or create a **Share
  link**; for any selection you can **Download**, **Move**, **Copy** or **Move
  to trash**, or **Clear selection**. Cross-dataset moves and copies run as
  cancellable background jobs.
- **Keyboard and mobile:** arrow keys move between entries (Grid view also uses
  left/right), **Space** toggles selection, **Enter** opens a folder or preview,
  and **Escape** clears the selection. The toolbar wraps and the table scrolls
  horizontally on narrow screens; the sidebar becomes the usual drawer.
- **Upload:** drag files onto the browser area or choose **Upload**. The queue
  sends resumable chunks, shows real byte progress, and offers **Pause**,
  **Resume**, **Cancel**, **Retry**, **Dismiss** and **Overwrite** when a file
  already exists. After a page reload an interrupted session is listed as
  **Interrupted**; choose **Resume** and select the same file to continue.
- **Preview:** clicking a file opens a preview dialog for raster images, audio,
  video, PDF and plain text. HTML and SVG always download instead of opening
  inline; other types offer **Download** only.
- **Trash:** **Move to trash** sends entries to the dataset trash for 30 days.
  The **Trash** section lists them with their original path, restores one item,
  and empties the trash after typing `EMPTY` to confirm.
- **My links:** the **My links** section lists download-only share links you
  created and lets you revoke them. Creating a link (from a selected entry or
  **New link**) asks for an expiry (7 days by default), an optional password and
  an optional download limit; the URL is shown once and must be copied then.
  A lost link can only be replaced by creating a new one. Link sharing is
  **off** after an upgrade until an administrator enables it in **Settings →
  Share links**; public reach (`share.<domain>`) is a separate admin opt-in
  and without it links work only on the LAN and NetBird.

The file browser uses the `/api/files/*` and `/api/share-links/*` API;
**Files** and **Datasets** also link to the **Search** page.

### Search and Ask

**Search** (`/search`) is available in both Easy and Advanced modes for every
signed-in user, including non-admin accounts (they see Dashboard, Files,
Search and Account). It only shows files your account can read — the same
live POSIX/ACL permission check as opening the file in the file browser.
Naslos runs no model or GPU: an administrator must first configure a model
connection in **Settings → Model connections** (a cloud provider API key, or a
reachable local Ollama/OpenAI-compatible server), then enable each dataset's
indexing after a dry scan. Cloud embedding and answer providers require
explicit provider+dataset consent; local providers do not. Until then search
still works by file name and keyword, and indexing is off.

- **Search.** Choose **All readable datasets** or one dataset, type a query
  (up to 512 characters) and press **Search**. Results include keyword and
  file-name matches plus semantic matches when an embedding model is
  configured for the dataset; the kind badge says keyword, name, semantic or
  keyword + semantic, and the Cloud/Local badge shows where indexing runs.
  Each result shows a snippet, its dataset/path and an **Open in Files** link
  to the containing folder.
- **Notices and paging.** If semantic search is unavailable (index not built
  yet, indexing disabled, rebuild in progress, corrupt index, model changed)
  or the embedding provider is down, the page keeps keyword/name results and
  shows an explicit notice (for example "The embedding provider is
  unavailable; showing keyword matches only."). A chunk-cap warning explains
  that newer files are searchable by name only. Use **Load more** to fetch the
  next page; loading, empty and error states (with **Retry**) are explicit.
- **Ask.** Select one dataset with an answer model configured, type a question
  (up to 2000 characters) and choose **Ask**. The answer streams in with a
  **Sources** list; each citation links to the file's folder in **Files**.
  Only passages your account can read are sent to the answer model, the
  model has no tools, and passages are treated as untrusted data. If the
  documents do not support an answer, the answer says so. Answers, questions
  and snippets are rendered as plain text (no images, raw HTML or external
  links). Prior turns are kept only in the browser tab — reloading or choosing
  **Clear conversation** removes them. **Ask** is disabled with an explanation
  when no answer model is configured for the selected dataset, or when cloud
  consent does not cover the configured answer provider (local providers do
  not need cloud consent). An admin can save the dataset indexing settings
  with the answer-provider cloud consent checkbox (recorded separately from
  the embedding provider consent when they differ) to enable Ask. Search and
  Ask have per-user rate limits; an
  over-limit request shows a retry-later error. Search notices also explain a
  missing cloud consent, a disabled/missing/rebuilding index or a provider
  outage while keyword results continue. Long conversations keep only recent
  context (up to 4000 characters per message, 20 000 total).

### Home

In Easy mode `/` is the household **Home** with five plain-language health
cards. Each card has its own loading, error (with **Retry**) and empty state and
a link to the page that resolves it:

| Card | Shows | Link |
| --- | --- | --- |
| **Storage** | pool health, capacity warnings at 90 % / 95 %, locked encrypted datasets, or "No storage yet" | `/pools` |
| **Last backup** | latest Buddy, cloud or local replication job across the three sources, or "No backups yet" | `/backups` |
| **Remote access** | Not set up / Disconnected / Connected; when connected without a managed domain it points at the raw NetBird IP dashboard and `<netbird-ip>:50000` Talos API rescue address | `/remote-access` |
| **Updates** | update state from the system upgrader (no check has run yet, a blocked reason when there is one, or available/up to date) | `/system` |
| **Alerts** | active issues (unhealthy pools, locked datasets, UPS on battery/low battery/shutdown) and which alert channels are set up | `/notifications` |

Non-admin users still see their readable storage/health issues, but the backup
jobs, updates and alert settings are marked **Admin only** rather than failing.
On a degraded pool, a locked dataset, a UPS event or a pending update, the card
names the problem and links to the page that resolves it (UPS issues link to
Notifications).

Advanced mode keeps the full dashboard: node/system information and live CPU
detail (model, per-core load and frequency, load averages, temperature when
exposed), ZFS pools, the locked-dataset banner, UPS card when configured,
historical reporting for 24 h / 7 d / 30 d, and System Information. App update
counts appear as a badge on the sidebar's Apps item and on the Apps page. There
is no bundled Prometheus or Grafana; see [`monitoring.md`](monitoring.md) and
[`reporting.md`](reporting.md).

### Apps

**Easy mode** (`/apps`) is a curated grid of household apps with a one-step
**Install** dialog. Opening an app loads its recommended values, schema
defaults, the folders available for its data and the domain defaults.

- **Folder for the app's data.** Pick from folders — datasets that have an
  enabled, browseable SMB share rooted at the dataset. A folder without an app
  registry record is shown disabled with a link to Advanced → Datasets to
  register it; a locked encrypted dataset or locked share is disabled with
  **Locked — unlock this dataset first**; a private dataset already attached to
  another app is disabled. Multiple folders are allowed; the empty state links
  to `/shares`. You can also install without selecting a folder when the app
  does not need one.
- **Who can use this app?** Choose **Only at home** (Local, LAN only),
  **Home + my devices** (Private, LAN plus your NetBird devices) or **Anyone on
  the Internet** (Public). In the **Easy** install dialog, **Home + my
  devices** is enabled whenever the API reports the `levels` capability (the
  shipped API does); it is disabled only when the capability is absent or both
  TLS and login are off. The Easy dialog does not check live Remote access
  status, a managed domain or TLS alone — the API enforces its own preflight
  (for example, Private requires TLS) and rejects an invalid install. The
  **Advanced** install/configure form additionally disables **Home + my
  devices** with guidance unless Remote access is connected, a managed domain
  exists and TLS is on, and falls back to Only at home when TLS is turned off.
  Choosing Public for an app with TLS or login off shows the unsafe-exposure
  warning and requires explicit confirmation; an app with both TLS and login
  off stays **Only at home**.
- **Install** uses the catalog defaults and a background job; progress is
  tracked by the app-jobs drawer. A privileged app requires the explicit
  privileged confirmation. Install errors stay inline in the dialog.

**Advanced mode** keeps the **Installed**, **Catalog** and **Sources** tabs:
schema-driven install forms, per-app environment variables stored in a Secret
mounted only into the app's main container, one-click per-app update and
**Update all**, live CPU/RAM/network usage, floating-tag image updates
(re-pull forced on apply), background catalog refresh, and the same
plain-language exposure selector in the install/configure forms (gated by the
API's `levels` capability, with TLS-off falling back to Local).

Exposure levels in plain words:

- **Only at home (Local)** — LAN only, no public DNS record.
- **Home + my devices (Private)** — keeps the local name for LAN clients and
  adds a route on `<subdomain>.<managed-domain>` with an allow-list of LAN and
  NetBird CIDRs, plus an **A** record to the node's NetBird IP through the
  managed DNS provider. It never gets a public CNAME/record. Moving away from
  Private, disconnecting remote access, disabling it or removing the managed
  domain deletes the owned record; LAN access stays on the local name.
- **Anyone on the Internet (Public)** — the existing public CNAME/route path.

Authelia rules are unchanged at every level. Full detail:
[`easy-mode.md`](easy-mode.md#easy-apps-apps-in-easy-mode),
[`app-catalog.md`](app-catalog.md#exposure--routing), and
[`app-catalog.md`](app-catalog.md#exposure-safety-in-the-ui).

### Folders

**Folders** (`/folders`) is the household entry point for storage. A folder is
one composed object: a ZFS dataset, an enabled browseable SMB share rooted at
it (optionally flagged **Use for Time Machine**), a permission preset and
optional daily **Keep versions** snapshots.

Choose **New folder** (or **Create your first folder**), pick a preset —
**Documents**, **Photos**, **Media**, **Backups** or **Time Machine** — and
adjust the name, storage pool, permission (**Only me**, **Household can read**,
**Household can read and write**), **Keep versions**, and **Use for Time
Machine** before **Create folder**. If any step fails, Naslos rolls back what
this request created and keeps the wizard open with the exact error; if a
rollback cannot remove something, the dialog names what was left behind.

Folder cards show the folder's size/usage, protocol and **Keep versions** /
**Time Machine** / **Locked** badges. Deleting a folder requires typing its
exact name; Naslos refuses to delete a dataset that is attached to an app or
VM, has another overlapping share, or is in use by a running job, and refuses
shares that are not an enabled browseable SMB share at a dataset root. Child
datasets and the folder's Keep-versions snapshots are destroyed with it. Other
datasets are listed read-only under **Other datasets (advanced)** with a link to
the Datasets page. Full detail: [`easy-mode.md`](easy-mode.md#folders) and
[`shares.md`](shares.md).

### Virtual machines

Open **Virtual Machines** to create, start, console into, snapshot and back up
a QEMU/KVM guest; disks live on the chosen ZFS pool and the browser console
works through the authenticated UI. Networking defaults to **NAT**: the guest
shares the node's network and you expose services with editable port forwards
(`node:port → guest:port`).

**LAN mode (opt-in)** gives a guest its own DHCP address on your physical
network. It is only offered when the node administrator has enabled it for
this node: a host bridge must already exist (a Talos `BridgeConfig`, for
example over a dedicated second NIC or a VLAN interface — the installer does
not create one by default), and the chart must set `virt.lanBridges` to that
bridge name. When enabled, the create/edit wizard shows a **LAN** choice, a
host-bridge picker, the guest's stable MAC (use it for a DHCP reservation on
your router) and the isolation warning below. Port forwards are unavailable in
LAN mode; switching back to NAT clears the bridge and starts with no forwards.
Changing the network mode of a running VM restarts it.

> **Warning:** a LAN VM is a peer on your physical network. It is outside
> Traefik and Authelia (no node domain, route or certificate), it can reach
> other LAN hosts, and any hostNetwork listener on this node (including the
> node API/UI management ports) is reachable from it. Only enable LAN mode for
> guests and networks you trust; see
> [docs/vm-lan-bridge.md](vm-lan-bridge.md) for the firewall/isolation notes
> and the safe bridge rollout. Note that the UI does not stop a LAN guest from
> reaching the NAS's own LAN-facing services — the bridge is a normal L2 link.

### Shares

Advanced mode's **Shares** page (`/shares`) manages SMB, NFS and Time Machine
shares: creation/edit, enabled/disabled state, the SMB address shown on each
card with a copy button, **Permissions** (the POSIX ACL editor with `private`,
`group-read`, `group-write` and `public-read` presets and an effective-access
preview), **Delete** (with guards), and **Locked** badges for shares on a locked
encrypted dataset. A share path must be on a ZFS dataset; custom datasets,
subfolder shares and NFS exports stay in Advanced mode. SMB previous versions
come from snapshots named in the Naslos format; optional audit logging is per
share. Full detail: [`shares.md`](shares.md#ui-shares-page) and
[`acl.md`](acl.md).

### Users and groups

The **Users** page lists username, display name, email, groups and
Active/Disabled status, with **+ New User**, edit, enable/disable and delete
actions. Disabling a user sets `shadowExpire` so the account stays present but
cannot sign in. The **Groups** page manages groups and their members.

Two groups matter in day-to-day use:

- **`naslos_users`** — the baseline group for household accounts; every user
  can read the dashboard/health, open **Account** (Advanced → Overview) or
  `/account` directly, and change their own password.
- **`naslos_admins`** — full administrator access (users, pools, shares, apps,
  settings) and mandatory 2FA.

The API enforces roles per request; Phase 2 keeps every owner route admin-only
(operator and read-only groups are not yet admitted by Authelia). Every user
changes their own password from **Account** (`/account`; in Easy mode open the
URL directly, since the Easy sidebar and Settings do not link to it) — the
current password is verified, failed attempts are rate-limited, and the change
updates both LDAP and the Samba password — and reaches the Authelia portal
there to register or manage TOTP/WebAuthn. With the SMTP alert channel configured, Authelia's one-time
elevated-session code is emailed; otherwise it is written to the fallback file
described in [`identity-sso.md`](identity-sso.md#2fa--sessions). Full detail:
[`identity-sso.md`](identity-sso.md) and
[`rbac-audit.md`](rbac-audit.md).

### Backups

**Backup** (`/backups`, also **System → Backups** in Advanced) has two backup
families:

- **Buddy backup** — push encrypted, zero-knowledge backups to another Naslos
  node. Create **This instance**'s identity (copy its public key for the
  receiving buddy; back up the identity file off-node), choose a dataset,
  Buddy URL(s), source name, cadence and **Keep newest**, then **Back up now**
  or let a **Schedule** run it; **Verify** checks a stored backup without
  touching ZFS. **Restore** pulls a chain from a Buddy URL, source name and
  chain into a destination dataset (confirm the destination by typing it).
  **Receive settings** chooses the unencrypted dataset this node receives into
  (validated through the agent). The separate **This buddy receives** card
  lists authorized peers and stored backups. The **Disaster recovery** card
  configures scheduled sealed copies of the config export and lets you restore
  them.
- **Cloud backup** (**Cloud backup**, `/backups/cloud`) — send encrypted ZFS
  chunks plus a signed manifest to Backblaze B2, Amazon S3, Cloudflare R2 or
  MinIO. Add a **Destination** (name, endpoint, region, bucket, prefix,
  access/secret key), **Test** it, then **Send now** or add a **Schedule**
  (dataset, destinations, cadence, run time UTC, **Keep lineages**). **Stored
  backups** lists chains and offers **Restore** into a new dataset (the parent
  must exist; the target must not exist yet) and **Verify backups**. Structure
  verification (the default) checks listings, signed manifests and DEK unwrap
  without downloading chunks; choose content mode to download, decrypt and hash
  every chunk. Private/LAN endpoints need the documented allowlist.

The bucket or buddy never holds plaintext or the dataset key; keep the **Buddy
identity** file, the **KEK Secret**, the dataset-key Secrets in `naslos-keys`
and any passphrases somewhere off this node. Full detail:
[`buddy-backup.md`](buddy-backup.md), [`cloud-backup.md`](cloud-backup.md) and
[`disaster-recovery.md`](disaster-recovery.md).

### Updates

**Settings → System** (`/system`) shows the running Naslos, chart, Talos and
Kubernetes versions. On an installer-provisioned node, **Check now** verifies
the newest eligible release pack and its checksums, and the **Upgrade
operations** card offers the steps in fixed order: **Naslos**, then **Talos**
(the node reboots and reconnects), then **Kubernetes**. One operation runs at a
time; etcd snapshots are taken, Helm rolls back on failure, A/B rollback is
detected, and the operation state survives the API restart/reboot. A
`make install-vm` node is not web-upgradable and the page points at
`make install-vm`.

**Reboot node** requests a reboot (type `reboot` to confirm); shares and apps
are offline until the node returns, and a reboot or upgrade is refused while a
job/transfer is in flight. See
[`operations.md`](operations.md#from-the-web-ui-installer-provisioned-nodes)
and [`installer-contract.md`](installer-contract.md#7-web-upgrades-fr-upd).

### Alerts and notifications

**Notifications** (`/notifications`) configures the four alert channels: ntfy
push, generic JSON webhook, SMTP email and RFC 5424 syslog. Each channel routes
events and has its own severity floor; credentials are write-only and never
returned. Capacity and quota alerts use persisted thresholds and fire once per
crossing; scrub errors fire once per distinct error report; disk health, SMART
self-test failures, pool health, job failures, UPS events and remote-access
lost/restored/cleanup-failed each raise their documented events. The Easy **Alerts** card summarises what needs attention and
which channels are configured. Full detail:
[`notifications.md`](notifications.md).

### Monitoring and disk health

Advanced mode's **Dashboard** shows live metrics (CPU detail, system/network
information, ZFS pools, UPS card when configured and historical reporting),
with 24 h / 7 d / 30 d history from an embedded append-only store. There is no
Prometheus requirement. **Disks → Disk Health** (`/disks/health`) lists every
whole disk with model/serial, pool/vdev, ZFS state and error counters, SMART
health/temperature/hours/wear and self-test results; it refreshes every 60 s
and health reads never wake a sleeping disk. **Scheduled self-tests** runs a
weekly short and monthly long SMART test per disk, skipping a scrub/resilver
and standby disks by default; **Run short** / **Run long** start one now.
A temperature above 55 °C or wear at/above 80 % raises a warning. Full detail:
[`monitoring.md`](monitoring.md), [`reporting.md`](reporting.md) and
[`operations.md`](operations.md#disk-health).

UPS power management lives under **Settings → UPS**; when configured, the
dashboard shows the UPS card and on-battery/low-battery/comms-lost alerts fire,
with a graceful node shutdown at the configured battery/time policy. See
[`ups.md`](ups.md). Day-2 network changes (links, addressing, MTU, DNS) are
under **Settings → Network** with a guarded `--mode=try` apply and saved-config
revert; see [`deployment.md`](deployment.md#day-2-network-changes-fr-net).

## Replacing a disk

### Check pool health first

Open **Pools → \<pool\>** (`/pools/<pool>`) and read the health summary:

- **State** — `ONLINE`, `DEGRADED`, `FAULTED`, `UNAVAIL`, `REMOVED`, etc.
- **Scan Status** — the last scrub/resilver result.
- **Errors** — any known data errors.
- **Device Configuration** — the data vdev tree (mirror/RAIDZ/data) with each
  disk's state and read/write/cksum counters. Special and log vdevs have their
  own **Special (metadata) vdev** and **Separate log (SLOG)** cards.
- A **Resilver in progress** / **Scrub in progress** card shows percent, rate
  and remaining time.

**Disks → Disk Health** (`/disks/health`) shows every whole disk's model and
serial, pool/vdev, ZFS state, SMART verdict, temperature, hours, wear and the
last short/long self-test. SMART health is read-only and standby-safe; a
virtio/USB/RAID disk may report SMART unavailable while its ZFS state still
shows.

Match the model and serial printed in Disk Health to the physical label to
identify the failed disk before removing anything. A failed pool member shows
`FAULTED`/`UNAVAIL`/`REMOVED`; a healthy member of a degraded pool may be
`ONLINE`/`OFFLINE`. **Replace disk** appears on the failed vdev's row; a
`disk_failure` alert fires for a FAILED SMART status or a
`FAULTED`/`OFFLINE`/`UNAVAIL`/`REMOVED` vdev, and a warning fires for high
temperature or wear.

### Supported online/offline/replace actions

The pool page offers the action valid for each vdev state:

| Vdev state / location | Actions |
| --- | --- |
| `FAULTED`, `UNAVAIL`, `REMOVED`, `DEGRADED`, `OFFLINE` leaf (data or special), or a member of a mirrored log | **Replace disk** |
| `ONLINE` member with a redundant sibling | **Offline** |
| `OFFLINE` member | **Online** |
| Member of a top-level mirror, or the mirror itself | **Detach** (on a leg) and **Attach disk** (on the mirror) |
| Single-disk (stripe) vdev | **Attach disk** (converts it to a mirror) |
| RAIDZ vdev | **Expand RAIDZ vdev by one disk** (not attach) |

Any member of a mirrored log or special vdev is serviced member-by-member
with **Replace disk** / **Offline** / **Online**; a plain log can be removed
only while idle and only through the log card's guard.

### Replace a failed disk step by step

1. Check the pool is redundant enough to keep running while degraded (a mirror
   or RAIDZ can usually lose one disk; a single-disk pool cannot). Make sure
   you have a backup of anything irreplaceable before touching the hardware.
2. Choose **Replace disk** on the failed vdev's row. The dialog explains that
   the replacement copies the pool's data and starts a resilver, and that the
   failed disk is removed from the vdev.
3. Pick the replacement:
   - a **free whole disk** listed by the dialog;
   - the pool's own **available (`AVAIL`) hot spare**, if it has one (using it
     consumes the spare into the vdev, so it is no longer a spare); or
   - tick **Replace in place (I already swapped the disk in the same slot)**
     after physically replacing the disk in the same slot.
4. If the selected disk contains another filesystem signature, tick the
   erase-confirmation box; Naslos requires that acknowledgement before wiping
   it. Type the **pool name** to confirm and choose **Replace disk**.
5. Watch the **Resilver in progress** card (percent, rate, remaining) and the
   **Scan Status** / pool state. The pool stays usable during the resilver.
   **Do not remove the new disk or reboot the node** while it runs. When it
   finishes, the pool should be `ONLINE` with no new errors; run a scrub if you
   want a full verification.
6. If you consumed a hot spare, add a new one later with **Add Hot Spare**.

For **Offline**/**Online** maintenance on a redundant member, use the same row
actions. `Offline` removes a disk from service (the pool becomes `DEGRADED`
until it is back); `Online` brings an `OFFLINE` disk back and may start a
resilver if it was replaced or faulted. **Attach disk** to a mirror or single
disk starts a resilver; **Detach** removes a mirror leg and reduces redundancy.

### Hot-spare auto-replace

Add a standby disk with **Add Hot Spare** on the pool page. The **Hot spares**
card lists each spare and its state; an `INUSE` spare is serving a failed disk
and cannot be removed until that disk is replaced.

The **Auto-replace failed disks** toggle is the per-pool opt-in (stored as the
`naslos:spare-autoreplace` ZFS user property on the pool root; new pools default
on, pools created before the feature default off). When on, the API health
watcher substitutes for ZED and consumes an available spare only when **all**
of these hold:

- the `FAULTED`/`UNAVAIL`/`REMOVED` leaf was seen on **two consecutive**
  checks (a recovered disk resets the count);
- no scrub or resilver is running on the pool;
- the vdev has no prior activation latch (a failed activation alerts once and
  is not retried);
- an `AVAIL` spare exists (the lowest vdev path is chosen when several do).

Each activation or failure sends one alert and writes one audit entry. See
[`operations.md`](operations.md#hot-spare--api-auto-replace-zed-substitute).

### What Naslos refuses

Naslos fails closed rather than running an unsafe `zpool` operation:

- A **new-disk replace** or **attach** disk must be a whole disk under `/dev`,
  must belong to no pool (active or exported), must not be mounted or held, and
  must not carry a ZFS label. Another filesystem signature needs the explicit
  wipe acknowledgement. The **system disk** is refused.
- Only a **same-pool `AVAIL` hot spare** is exempt from the in-pool/ZFS-label
  guard for **Replace disk**; any other in-pool or labelled disk, and any
  `INUSE` spare, is refused. A hot spare is not a valid **Attach disk** target.
- **Replace**, **Attach** and **Detach** require typing the pool name and are
  admin-only and audited.
- **Attach/detach** are mirror/single-disk operations only; a **RAIDZ vdev is
  never attached to or detached from** here — use **Expand RAIDZ vdev by one
  disk**, which is permanent and cannot be undone. Detaching the last usable
  leg of a mirror is refused.
- **Offline** refuses a hot spare, the only disk of a stripe, the last usable
  leg of a mirror/RAIDZ, and the only usable disk of a single special/log/dedup
  group. A hot spare cannot be taken offline.
- A **scrub, resilver or RAIDZ expansion in flight** refuses attach and detach;
  a **replace** is refused while an expansion runs (it is allowed during a
  scrub/resilver and queues its own resilver). Removing a special vdev is not
  allowed; a plain log can be removed only while idle and never during a scan.
- Cache (L2ARC) and `dedup` vdevs are not offered as data replace or mirror
  attach targets.

Other safety caveats: a degraded mirror/RAIDZ has lost redundancy, so a second
failure before the resilver finishes can lose the pool; do not run a long SMART
self-test on a disk holding the only copy of data during a rebuild; and keep
other backups current. Full detail:
[`storage-zfs.md`](storage-zfs.md#replacing-a-disk-fr-sto-16),
[`storage-zfs.md`](storage-zfs.md#resilver-progress) and
[`spec.md`](spec.md).

## Unlocking after a reboot

Encrypted datasets stay **locked** after a reboot by design. Talos's ZFS boot
service imports pools without loading encryption keys, so the dataset has no
mountpoint (`keystatus=unavailable`) until an administrator unlocks it. There
is no automatic unlock. Full threat model and custody rules:
[`dataset-encryption.md`](dataset-encryption.md#boot-and-key-custody-on-talos).

### Unlock in the UI

1. Sign in as an administrator after the node has booted.
2. The Advanced dashboard shows an **N datasets locked — Unlock** banner, and
   the Easy Home **Storage** card and **Alerts** card report locked datasets.
   Follow the link to the owning pool (`/pools/<pool>`).
3. On the pool's dataset card, a locked encrypted dataset has a **Locked** badge
   and an **Unlock** button:
   - a **raw-key** dataset (the key is stored in a `naslos-dataset-key-*`
     Secret in the `naslos-keys` namespace) unlocks directly when you choose
     **Unlock**;
   - a **passphrase-keyed** dataset opens **Unlock dataset** and asks for the
     passphrase. It is used only for this boot, is never stored by Naslos, and
     must be re-entered after every reboot.
4. Unlocking loads the key, mounts the dataset and triggers the share/app
   reconcile: shares and apps on that dataset are restored automatically. The
   same dataset card has **Lock** (confirmed; refused while the root or a
   descendant is mounted) and **Rotate key** for an unlocked encryption root
   (raw key or passphrase).

The advanced API equivalents are admin-only `POST /api/datasets/unlock`
(`{name}` or `{name, passphrase}`) and `POST /api/datasets/lock`; see
[`dataset-encryption.md`](dataset-encryption.md#implemented-shape) and
[`api.md`](api.md).

### Share and app preflight while locked

A locked dataset is treated as unserviceable, so Naslos never serves an empty
mountpoint:

- Creating or editing a **share** whose path is on or beneath a locked dataset
  is refused with a message naming the dataset and the Unlock flow. On
  reconcile, locked shares are skipped (not served) and a failed dataset read
  withdraws shares under a known-encrypted dataset fail-closed. Unlocking
  restores the share automatically.
- Attaching an **app** dataset on or beneath a locked dataset is refused on
  install/upgrade/edit. A locked app's route is withdrawn and the app carries a
  locked status; unlocking re-applies the route. In Easy Apps, a locked folder
  is disabled in the picker with **Locked — unlock this dataset first**.
- The dashboard banner, Easy Home cards and Dataset/Share/App badges all come
  from the same lock-state detection; a home/read failure does not let a share
  or app be served with unknown key state.

### Key custody

- **Raw-key datasets** have a generated 32-byte key stored in a Secret named
  `naslos-dataset-key-*` in the dedicated `naslos-keys` namespace. That
  namespace is kept across Helm uninstall (`helm.sh/resource-policy: keep`) and
  also holds cloud/DDNS/NetBird credentials. The system config export **never**
  contains these Secrets and reports `fullRestore:false`; keep off-node copies
  of the dataset-key Secrets in `naslos-keys`, the KEK Secret, and the Buddy
  identity file. Losing a raw-key Secret loses the data.
- **Passphrase-keyed datasets** store no key; the passphrase is supplied once
  at creation and re-entered after each reboot. Losing it loses the data.
- `POST /api/datasets/change-key` rotates an encryption root's wrapping key
  (`raw` mints a fresh key into the Secret; `passphrase` replaces it with no
  Secret to keep). Keys and passphrases never appear in argv, environment, logs,
  errors, API responses or a persistent host file.
- Key material is never printed by the UI; for recovery, copy the Secret
  off-node through your own secret-management procedure, not into a PR or a
  chat.

See [`dataset-encryption.md`](dataset-encryption.md#keys-live-in-their-own-namespace)
and [`dataset-encryption.md`](dataset-encryption.md#key-rotation-and-key-backup-fr-enc-10).

## Remote access (NetBird)

### What it is

Remote access uses [NetBird](https://netbird.io), a peer-to-peer WireGuard
overlay, through the official `siderolabs/netbird` Talos system extension. The
client runs at OS level as the `ext-netbird` service, independent of Kubernetes,
Traefik and the API, so it keeps working while the cluster is down and gives
you a rescue path. Naslos does **not** host the NetBird management, signal or
relay servers: NetBird Cloud is the default, and a self-hosted management server
is optional (HTTPS origin only, with an explicit private-network opt-in).

The admin-only page is **Remote access** (`/remote-access`, also setup wizard
step 7, linked in both Easy and Advanced navigation and from the Easy Home
card). A non-admin sees **Admin only** and no actions. Technical record:
[`netbird.md`](netbird.md).

### Create an account and a setup key

1. Open the **Remote access** page. Under **Connect this NAS**, step 1 links to
   **Create a free NetBird account** (`https://app.netbird.io` / `https://netbird.io`).
   Create or choose your NetBird account.
2. Create a dedicated group named **`naslos`** for this NAS.
3. Remove or replace the default all-to-all policy, then create the recommended
   scoped policies (NetBird policies are allow-only):

   | Policy | Source | Destination | Protocol / port | Direction |
   | --- | --- | --- | --- | --- |
   | 1 (required) | your trusted user/device group | `naslos` | TCP **443** | unidirectional |
   | 2 (optional, admin devices only) | your admin device group | `naslos` | TCP **50000** | unidirectional |

   - **Never use the built-in `All` group** in a policy source or destination.
   - Policy 1 covers the dashboard, Authelia login and every app route through
     Traefik. Policy 2 allows the Talos API rescue endpoint (`:50000`); keep it
     off general user groups.
   - Do not allow UDP, ICMP or other ports unless a specific need is proven;
     replies are stateful. See the NetBird
     [access-control docs](https://docs.netbird.io/manage/access-control).
4. In the NetBird app, create a **one-off or limited-use** setup key and set
   its auto-assigned group to **`naslos`**. A one-off key is safest because it
   cannot enrol another device later. Keep it only until you paste it into
   Naslos.

### Connect, check status and disconnect

1. On **Remote access**, paste the key into the **Setup key** field (it is a
   password field, is never echoed, logged or placed in a URL, and is cleared
   from the page on submit).
2. Leave **Management URL** empty for NetBird Cloud. For a self-hosted server,
   enter an `https://` origin and tick **Allow a private management URL** only
   if it runs on a private/home address.
3. Choose **Connect**. Connect is immediate: it restarts the NetBird service,
   usually in a few seconds, and does **not** reboot the NAS. The page shows a
   pending state and polls until the node is connected.
4. **Status** shows connected/disconnected/not set up, the **NetBird IP**, the
   service state, **Last applied** and **Last poll**, and the dashboard URL:
   - with a managed domain: the `nas.<domain>` address (the API publishes an
     **A** record to the NetBird IP through OVH/Cloudflare and renders
     LAN+NetBird-allowlisted routes using the wildcard TLS certificate);
   - without a managed domain: the raw `https://<netbird-ip>` rescue URL and
     the Talos API address `<netbird-ip>:50000` with the certificate-warning
     caveat.

   Any management DNS, route, certSAN or Authelia error, a pending key cleanup
   (`setupKeyPending`) or a failed cleanup (`cleanupFailed`) is shown there.
5. **Disconnect** requires confirmation. It stops the local client and removes
   the managed dashboard/app DNS records. It does **not** delete the peer on the
   NetBird management server — Naslos stores no NetBird API token, so the peer
   stays listed offline until you remove it in the NetBird dashboard. A later
   Connect needs a fresh setup key. If cleanup gets stuck, **Clear cleanup**
   (confirmed DELETE) clears a failed cleanup record.
6. The setup key is removed from the machine configuration and its Secret after
   successful enrolment; you only need a fresh key again if the peer or login
   is invalidated. The machine config is replaced rather than appended, so the
   key is not left behind. Never read, edit or print
   `/var/lib/netbird/config.json` (it holds the peer's private key); to change
   identity, disconnect and enrol with a fresh setup key.

### Add a phone or laptop

Once connected, **Add a phone or laptop** lists the steps:

1. Download and install the official NetBird app from
   [netbird.io/download](https://netbird.io/download) (Windows, macOS, Linux,
   iOS and Android).
2. Sign in to the same NetBird account and connect the device.
3. Put the device in a group allowed by your policy: TCP 443 from trusted
   devices to `naslos`; TCP 50000 only for admin devices.
4. Open the dashboard URL from **Status**. Without a managed domain, use the raw
   NetBird IP URL and accept the certificate warning; Talos API rescue is at
   `<netbird-ip>:50000`.

### Private vs Public app exposure

The **Who can use this app?** choice on apps (Easy install dialog and Advanced
install/configure forms) maps to three levels:

- **Only at home (Local)** — LAN only, no public DNS record.
- **Home + my devices (Private)** — the local hostname for LAN clients plus
  `<subdomain>.<managed-domain>` as an **A** record to the connected NetBird IP
  through the managed DNS provider, and a Traefik route whose allow-list is the
  LAN CIDRs plus the NetBird CIDR(s) (default `100.64.0.0/10`, RFC 6598 CGNAT
  and not public). A Private app **never** gets a public CNAME/record in any
  state (connected, disconnected, disabled, conflicted or startup). It needs
  Remote access connected, a managed domain and TLS; Authelia rules are
  unchanged. Moving to another level, disconnecting, disabling or removing the
  domain deletes the owned A record; LAN access stays on the local name.
- **Anyone on the Internet (Public)** — the public CNAME/route path.

DNS ownership rules (shared with dynamic DNS): a platform-created record is
updated/deleted only by the platform; a pre-existing matching A record is
adopted and never deleted; any other record at the name is left untouched and
reported as a DNS error; a credential/provider change deletes the old owned
record before overwriting credentials; config import runs the same
cleanup-before-overwrite. The management record is only ever `nas.<domain>`;
the Private reconciler only ever touches Private app A records. See
[`easy-mode.md`](easy-mode.md#remote-access-remote-access-in-easy-and-advanced)
and [`netbird.md`](netbird.md#n4--private-app-exposure).

### No managed domain: raw-IP rescue path

If the node has no managed DNS domain, Naslos cannot publish `nas.<domain>` or
Private app hostnames (D8). It still gives you rescue access while connected:

- **Dashboard by raw IP:** open `https://<netbird-ip>` and accept the
  certificate warning (Traefik's default certificate). The API renders a
  raw-IP dashboard route (`Host(<netbird-ip>)`) allowed only from the NetBird
  CIDR(s) and wires the connected IP into Authelia as an exact-host cookie and
  admin two-factor/one-factor rule (no wildcard), so login completes on the raw
  address.
- **Talos API rescue:** `talosctl` (with the admin `talosconfig` from the
  recovery ZIP) can reach the node at `<netbird-ip>:50000` under Policy 2.
  The Talos API certificate includes the `wt0` overlay IP automatically; the
  managed domain name is added to `machine.certSANs` only when a managed domain
  exists.
- The Easy Home **Remote access** card explains that no DNS name can be
  published in this case and offers both the raw-IP dashboard URL and the
  `<netbird-ip>:50000` address.

### Lockout, rescue and removal

- **LAN access is independent of NetBird.** If the management server, tailnet
  policy or a peer is broken, administer the node from the LAN through the web
  UI or the Talos API. No reboot is needed to disconnect/reconnect: the
  extension service restarts on config apply/delete.
- **Never read, edit or print `/var/lib/netbird/config.json`** (it holds the
  peer private key). To change identity, disconnect and enrol with a fresh
  setup key.
- **Removing the peer:** stop it locally with **Disconnect**, then delete the
  peer in the NetBird dashboard (or revoke the setup key). Naslos does not claim
  server-side deletion because it stores no NetBird API token.
- **Control plane:** etcd `advertisedSubnets`/`listenSubnets` (on the
  `EtcdMemberConfig` document) and kubelet `nodeIP.validSubnets` are pinned to
  the LAN subnet, so `wt0` is never
  advertised as the etcd peer address and disconnecting NetBird does not force
  an address re-pick.
- **Alerts:** while enabled, the API polls status and raises
  `remote_access_lost` when `ext-netbird`/`wt0` goes down and
  `remote_access_restored` when it returns; a terminal cleanup failure raises
  `remote_access_cleanup_failed`.
- **Firewall note:** a Talos ingress firewall is not configured by default. If
  you enable the optional Cilium host firewall, it admits the NetBird CIDR on
  TCP 443 and 50000; if you later enable the Talos ingress firewall, add a
  `NetworkRuleConfig` allowing the NetBird CIDR to TCP 443 and 50000 as well,
  or NetBird peers will be dropped.
- **Network changes:** an FR-NET network change and a remote-access change
  cannot overlap; both return `409` while the other is pending (shared
  node-config lock).

Operator reference: [`operations.md`](operations.md#netbird-remote-access-disconnect-and-rescue)
and [`netbird.md`](netbird.md#recommended-netbird-access-policy).

## Recovery and disaster recovery

Two different artifacts matter; neither replaces the other:

| Artifact | Holds | Use it for |
| --- | --- | --- |
| **Config export** (`/api/system/config/export`) | declarative application records and API-owned node settings; no secrets | recreating the *policy* of the node |
| **Installer recovery ZIP** | `talosconfig`, machine config, Talos secrets, `kubeconfig`, schematic/ISO facts | rebuilding a lost control plane |

Full end-to-end story: [`disaster-recovery.md`](disaster-recovery.md).

### Config export and import

- **Export:** `GET /api/system/config/export` is an admin-only owner route that
  downloads a versioned, secret-free JSON snapshot (`kind:
  "naslos-config-export"`). It includes shares, storage and scrub schedules,
  Buddy/cloud schedules, cloud destinations (without credentials), domains,
  DDNS entries (without credentials), app records (secret values redacted),
  dataset registry entries and API-owned node settings (Buddy receive, UPS
  settings without credentials, SMART self-tests, DR schedule/targets, setup
  state, server basics). It always
  reports `fullRestore:false` and `backupGaps`; it is not a data backup and
  never contains credentials, Secrets, the Buddy identity/KEK or dataset keys.
- **Import:** `POST /api/system/config/import` accepts only that envelope. By
  default it returns a **dry-run** report; `?apply=true&confirm=apply` commits
  it. It matches records by natural key, never deletes unrelated records, never
  writes a Secret or credential, and never installs apps (app records are
  reported skipped with the reinstall follow-up). There is no file-upload
  control in the UI for a downloaded export; use the admin-only API route (see
  [`api.md`](api.md) for the request and curl shape).
- **Scheduled config backup (UI):** **Backups → Disaster recovery** configures
  a cadence and keep count with one or more cloud destinations and/or Buddy
  receiver base URLs. It seals the config export (cloud key hierarchy for S3;
  Buddy sealing and Ed25519 signing for a Buddy peer), runs **Back up now** or
  on schedule, and shows **Restore from a backup** with **Dry run** and
  **Restore** actions for each listed remote copy. Tick the **Buddy identity
  and KEK escrow checklist** as you store each required secret off-node.
- Restoring a scheduled backup feeds the same dry-run/apply config import flow,
  so review the report before applying.

### Administrator lockout recovery (installer recovery ZIP)

Lost password and lost second factor (TOTP/WebAuthn) look the same from the
sign-in page; both are recoverable from the installer **recovery ZIP** or an
existing admin `talosconfig`, without a reinstall:

1. Unzip the recovery ZIP on a workstation. It contains `kubeconfig`,
   `talosconfig`, the machine config and the Talos secrets bundle. Export
   `KUBECONFIG` from it and check `kubectl -n naslos get pods`; if the
   kubeconfig is missing/expired, regenerate it with
   `talosctl --talosconfig ./talosconfig -n <node-ip> kubeconfig ./kubeconfig`.
2. Reset the password through the trusted path (LDAP and Samba stay in sync):
   POST to `/api/users/<uid>/password` from the terminal pod with the proxy
   Secret, `Remote-User: <uid>`, `Remote-Groups: naslos_admins` and the JSON
   password body. The exact command and response diagnostics are in
   [`operations.md`](operations.md#account-recovery-administrator-lockout).
3. Remove a lost second factor in the Authelia container:
   `authelia storage user totp delete <uid>` for a lost authenticator, or
   `authelia storage user webauthn delete <uid> --all` for lost passkeys/keys.
4. Sign in at `https://<domain>/authelia` with the new password and re-enrol
   TOTP or WebAuthn from the portal (or **Account**).
5. If the API pod itself will not start, follow the manual recovery steps
   (rollback/troubleshoot, then etcd snapshot if the control plane is gone) in
   [`operations.md`](operations.md#account-recovery-administrator-lockout)
   before resetting the password.
6. Keep the recovery ZIP safe. It also carries the warning that
   `/var/lib/naslos/buddy-identity.json` is the Buddy backup KEK; without it,
   backups are unreadable.

### Restore backups (Buddy and cloud)

- **Buddy:** **Backups → Restore** asks for the **Source name**, **Buddy URL**,
  **Destination dataset**, optional **Chain** (newest by default) and a typed
  **Confirm destination** matching the destination dataset. The receiver must
  authorize your instance's public key for that source; the Backup page only
  lists authorized peers under **This buddy receives** and has no browser
  control to authorize a new key. Authorize it with the enrollment flow in
  [`buddy-backup.md`](buddy-backup.md#51-receiver-a-naslos-instance)
  (`buddyctl enroll --token …`, or an admin `POST /api/buddy/peers`). Verify a
  chain without writing first with **Verify** in the schedules table; restore
  is byte-identical and checks manifest/envelope integrity (a tampered chunk
  fails). Keep the backup identity file and KEK off-node or you cannot
  decrypt.
- **Cloud:** **Cloud backup → Stored backups** selects a destination and source,
  lists chains and offers **Restore** into a **New dataset** (must not exist
  yet; its parent must exist). A restore does a LIST-only preflight (no object
  download) and then a single streaming receive that verifies the signed
  manifest and authenticates every chunk; run **Verify backups** in content
  mode beforehand if you want every chunk hashed before writing. Cloud sends of
  an encrypted dataset are raw and restore needs the dataset key (from the
  local Secret, or the write-only `Dataset key (hex)` on a fresh NAS). Restore
  never overwrites in place.
- After restoring data, re-create/import the dataset registry entry and point
  the share at the restored path.

### Running the documented DR sequence

On a replacement node (or the scratch DR drill), follow the ordered runbook in
[`disaster-recovery.md`](disaster-recovery.md#recovery-runbook-end-to-end):

1. **Fresh install** the node with the desktop installer (or `deployment.md`)
   and bring the UI up. Do not create shares, domains or apps yet.
2. **Restore the control plane** if it was lost: use the installer recovery ZIP
   (`talosconfig`, machine config, Talos secrets, `kubeconfig`) before the
   config import.
3. **Config import:** upload the last export through the API dry-run/apply, or
   use **Backups → Disaster recovery → Restore** (dry run, then restore). Then
   re-enter provider/DDNS/cloud credentials and secret app values from your
   off-node copies; records needing credentials are listed in
   `requiresCredentials`, and apps must be reinstalled from the catalog.
4. **Pools and data:** if the disks survived, import the pools in **Pools**
   and re-apply shares (config import never pushes share config for you). If
   the pools must be recreated, create or import a pool first (**Storage**/
   **Pools**), then restore from **Cloud backup** or **Buddy** into a dataset in
   that pool, then register the recovered dataset and point the share at it.
5. **Secrets and encryption:** restore the offline copies of the Buddy
   identity file, the KEK Secret, the dataset-key Secrets in `naslos-keys`,
   passphrases and provider credentials; unlock encrypted datasets after boot
   (see [Unlocking after a reboot](#unlocking-after-a-reboot)).
6. **Reconnect remote access** if needed: the NetBird setup key is single-use
   and is removed after enrolment, so it is never in the config export;
   disconnect/enrol with a fresh key and the same policy.

The secret-recovery table and the escrow checklist are in
[`disaster-recovery.md`](disaster-recovery.md#what-is-not-in-the-export-and-how-each-secret-is-recovered).
For upgrade rollback, network-change recovery and other operator recovery
paths, see [`operations.md`](operations.md#manual-recovery) and
[`operations.md`](operations.md#network-recovery).

## Where to read more

| Topic | Detailed document |
| --- | --- |
| Normative requirements, API and data contracts | [`spec.md`](spec.md) |
| Architecture, components and trust boundaries | [`architecture.md`](architecture.md) |
| HTTP API routes and request shapes | [`api.md`](api.md) |
| Easy mode, setup wizard, Folders, Home and Apps | [`easy-mode.md`](easy-mode.md) |
| NetBird remote access, policy and rescue | [`netbird.md`](netbird.md) |
| ZFS pools, datasets, snapshots and disk replacement | [`storage-zfs.md`](storage-zfs.md) |
| Dataset encryption, key custody and unlock | [`dataset-encryption.md`](dataset-encryption.md) |
| SMB, NFS, Time Machine, ACLs and previous versions | [`shares.md`](shares.md), [`acl.md`](acl.md) |
| SSO, 2FA, roles and self-service account | [`identity-sso.md`](identity-sso.md), [`rbac-audit.md`](rbac-audit.md) |
| App catalog, exposure and routing | [`app-catalog.md`](app-catalog.md) |
| Backups and disaster recovery | [`buddy-backup.md`](buddy-backup.md), [`cloud-backup.md`](cloud-backup.md), [`disaster-recovery.md`](disaster-recovery.md) |
| Updates, disk health, UPS, network changes, lockout recovery | [`operations.md`](operations.md), [`deployment.md`](deployment.md) |
| Alerts and monitoring | [`notifications.md`](notifications.md), [`monitoring.md`](monitoring.md), [`reporting.md`](reporting.md) |
| Virtual machines, terminal, MCP | [`virtual-machines.md`](virtual-machines.md), [`terminal.md`](terminal.md), [`mcp.md`](mcp.md) |
| Desktop installer contract | [`installer-contract.md`](installer-contract.md) |
