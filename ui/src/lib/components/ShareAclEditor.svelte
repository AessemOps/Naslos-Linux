<script lang="ts">
  // POSIX ACL permission editor for one share (FR-ACL-03/04/05). It shows the
  // live ACL, offers ONLY the allow-listed presets, resolves the selected LDAP
  // groups to gids server-side, requires an explicit confirmation before a
  // recursive apply, and previews effective access across the share-level and
  // filesystem-ACL layers.
  //
  // The editor never builds an ACL entry list itself: the API maps the preset
  // and group selection, enforces the service-account guard, and the
  // privileged agent applies it. Nothing here can grant arbitrary permissions.
  import { onMount } from 'svelte';
  import { api, ApiError } from '$lib/api';
  import Button from '$lib/components/Button.svelte';
  import FormField from '$lib/components/FormField.svelte';
  import Icon from '$lib/components/Icon.svelte';
  import Modal from '$lib/components/Modal.svelte';
  import { confirmAction } from '$lib/stores/confirm';

  export let share: string;
  export let onClose: () => void = () => {};

  interface AclEntry {
    tag: { kind: string; id?: number };
    permissions: { read: boolean; write: boolean; execute: boolean };
  }

  interface AclResponse {
    share?: string;
    path: string;
    owner: string;
    group: string;
    mode: string;
    isDirectory: boolean;
    preset?: string;
    access: AclEntry[];
    default?: AclEntry[];
    extraGroups: number[];
    extraGroupNames: string[];
    acltype: string;
    xattr: string;
    aclSupported: boolean;
    aclSupportError: string;
  }

  interface Preset {
    id: string;
    label: string;
    description: string;
    mode: string;
  }

  interface AccessLayer {
    layer: string;
    grants: boolean;
    reason: string;
  }

  interface EffectiveAccess {
    uid: number;
    gids: number[];
    aclPermission: string;
    shareAllows: boolean;
    allowed: boolean;
    decidedBy: string;
    layers: AccessLayer[];
  }

  // FR-ACL-08: the dataset's ACL type and the scope a migration would touch.
  interface AclTypeView {
    dataset: string;
    path: string;
    acltype: string;
    xattr: string;
    descendants: string[];
    supportedTargets: string[];
  }

  let loading = true;
  let loadError = '';
  let actionError = '';
  let actionOk = '';
  let acl: AclResponse | null = null;
  let presets: Preset[] = [];
  let groups: string[] = [];
  let users: string[] = [];

  let selectedPreset = '';
  // LDAP group names the operator selected. The API resolves these to gids.
  let selectedGroups: string[] = [];
  let inherit = false;
  let recursive = false;
  let saving = false;

  let previewUser = '';
  let preview: EffectiveAccess | null = null;
  let previewBusy = false;
  let previewError = '';

  // Dry-run preview (FR-ACL-09): the mode/entries a write WOULD produce.
  let dryRunBusy = false;
  let dryRun: AclResponse | null = null;
  let dryRunError = '';

  // ACL-type migration (FR-ACL-08), explicit only.
  let aclType: AclTypeView | null = null;
  let migrateOptions: string[] = [];
  let aclTypeLoading = true;
  let aclTypeError = '';
  let migrateTarget = '';
  let migrateBusy = false;
  // Default off: a non-recursive migration changes only this dataset's own
  // acltype; inheriting descendants still follow it (the property inherits).
  let migrateRecursive = false;
  // The applied migration's snapshot/rollback, so the documented recovery path
  // is actionable (copyable) after the change.
  let migrateResult: {
    previousAcltype: string;
    acltype: string;
    snapshot: string;
    rollback: string;
    recursive: boolean;
    descendants: string[];
  } | null = null;

  function message(e: unknown): string {
    return e instanceof Error ? e.message : String(e);
  }

  // `rollback_instructions` is prose with backtick-delimited commands. Pull the
  // commands out so the panel can show copyable shell lines, not a paragraph.
  function rollbackCommands(text: string): string[] {
    return Array.from(text.matchAll(/`([^`]+)`/g)).map((m) => m[1].trim());
  }

  function permLabel(p: { read: boolean; write: boolean; execute: boolean }): string {
    return `${p.read ? 'r' : '-'}${p.write ? 'w' : '-'}${p.execute ? 'x' : '-'}`;
  }

  function entryTag(entry: AclEntry): string {
    const kind = entry.tag.kind;
    if (kind === 'UserObj') return 'user::';
    if (kind === 'GroupObj') return 'group::';
    if (kind === 'Mask') return 'mask::';
    if (kind === 'Other') return 'other::';
    if (kind === 'User') return `user:${entry.tag.id}:`;
    if (kind === 'Group') return `group:${entry.tag.id}:`;
    return `${kind}:`;
  }

  async function loadAcl() {
    loading = true;
    loadError = '';
    try {
      acl = await api<AclResponse>(`/api/shares/${encodeURIComponent(share)}/acl`);
      selectedPreset = acl.preset ?? '';
      // Only named groups go into the picker's selection; an unnamed gid is
      // preserved separately through `preservedGids()` so an empty name never
      // reaches the API's name resolution.
      selectedGroups = (acl.extraGroupNames ?? []).filter((name) => name !== '');
      inherit = (acl.default?.length ?? 0) > 0;
    } catch (e) {
      loadError = `Could not load the ACL: ${message(e)}`;
    } finally {
      loading = false;
    }
  }

  async function loadSupporting() {
    try {
      const data = await api<{ presets: Preset[] }>('/api/shares/acl/presets');
      presets = Array.isArray(data.presets) ? data.presets : [];
    } catch {
      // The picker stays empty; the error surfaces on save.
    }
    try {
      const data = await api<Array<{ cn?: string; name?: string }>>('/api/groups');
      groups = (Array.isArray(data) ? data : [])
        .map((g) => g.cn || g.name || '')
        .filter(Boolean);
    } catch {
      // Group picker stays empty.
    }
    try {
      const data = await api<Array<{ uid: string }>>('/api/users');
      users = (Array.isArray(data) ? data : []).map((u) => u.uid).filter(Boolean);
    } catch {
      // User picker stays empty.
    }
  }

  function toggleGroup(gid: string) {
    selectedGroups = selectedGroups.includes(gid)
      ? selectedGroups.filter((g) => g !== gid)
      : [...selectedGroups, gid];
  }

  // The picker selects LDAP group names; the API resolves them to numeric gids
  // because the node has no LDAP NSS name service. `extraGroups` and
  // `extraGroupNames` are index-aligned, so a live gid with no LDAP name reads
  // as "gid N" and is carried back into the next write unchanged (a
  // `setfacl --set` write replaces the whole set, so dropping it would revoke
  // that group).
  function groupNameForGid(gid: number): string {
    const index = (acl?.extraGroups ?? []).indexOf(gid);
    const name = index >= 0 ? (acl?.extraGroupNames?.[index] ?? '') : '';
    return name || `gid ${gid}`;
  }

  // Numeric gids in the live ACL that have no LDAP name; sent back verbatim so
  // the write preserves them.
  function preservedGids(): number[] {
    const out: number[] = [];
    (acl?.extraGroups ?? []).forEach((gid, index) => {
      const name = acl?.extraGroupNames?.[index] ?? '';
      if (!name && !out.includes(gid)) out.push(gid);
    });
    return out;
  }

  async function applyPreset() {
    if (!acl) return;
    actionError = '';
    actionOk = '';
    if (!selectedPreset) {
      actionError = 'Choose a preset.';
      return;
    }
    if (recursive) {
      const ok = await confirmAction({
        title: 'Apply to existing files',
        message:
          `This will set the access ACL on every existing file and folder under “${acl.path}” ` +
          `(${presets.find((p) => p.id === selectedPreset)?.label ?? selectedPreset}` +
          `${inherit ? ', with inherited permissions for new files' : ''}). ` +
          'This cannot be undone automatically.',
        confirmLabel: 'Apply recursively',
        tone: 'danger',
        typedConfirmation: acl.path
      });
      if (!ok) return;
    }
    saving = true;
    try {
      const body = {
        preset: selectedPreset,
        groups: selectedGroups,
        extra_gids: preservedGids(),
        inherit: inherit && acl.isDirectory,
        recursive,
        confirm_path: recursive ? acl.path : undefined
      };
      const updated = await api<AclResponse>(
        `/api/shares/${encodeURIComponent(share)}/acl`,
        {
          method: 'PUT',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify(body)
        }
      );
      acl = updated;
      selectedPreset = updated.preset ?? selectedPreset;
      actionOk = recursive
        ? 'Applied the preset to this folder and every existing file.'
        : 'Applied the preset.';
      if (previewUser) await runPreview();
    } catch (e) {
      actionError = e instanceof ApiError ? e.message : message(e);
    } finally {
      saving = false;
    }
  }

  async function runPreview() {
    if (!previewUser) {
      preview = null;
      return;
    }
    previewBusy = true;
    previewError = '';
    try {
      preview = await api<EffectiveAccess>(
        `/api/shares/${encodeURIComponent(share)}/acl/preview`,
        {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ user: previewUser })
        }
      );
    } catch (e) {
      preview = null;
      previewError = e instanceof ApiError ? e.message : message(e);
    } finally {
      previewBusy = false;
    }
  }

  // Dry-run: ask the API what the current selection WOULD produce, without
  // applying it and without recording a write (FR-ACL-09). The request captures
  // the selection key it was made for, so a response that no longer matches the
  // current selection is dropped instead of repopulating a stale preview.
  async function previewDryRun() {
    if (!acl || !selectedPreset) {
      dryRunError = 'Choose a preset first.';
      return;
    }
    const key = currentDryRunKey;
    dryRunBusy = true;
    dryRunError = '';
    try {
      const result = await api<AclResponse>(`/api/shares/${encodeURIComponent(share)}/acl`, {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          preset: selectedPreset,
          groups: selectedGroups,
          extra_gids: preservedGids(),
          inherit: inherit && acl.isDirectory,
          recursive,
          dry_run: true
        })
      });
      // Drop the response when the selection changed while it was in flight.
      if (key === currentDryRunKey) dryRun = result;
    } catch (e) {
      if (key === currentDryRunKey) {
        dryRun = null;
        dryRunError = e instanceof ApiError ? e.message : message(e);
      }
    } finally {
      dryRunBusy = false;
    }
  }

  async function loadAclType() {
    aclTypeLoading = true;
    aclTypeError = '';
    try {
      const data = await api<AclTypeView>(
        `/api/shares/acl/type?path=${encodeURIComponent(acl?.path ?? '')}`
      );
      aclType = data;
      migrateOptions = data.supportedTargets.filter((t) => t !== data.acltype);
      migrateTarget = migrateOptions[0] ?? '';
    } catch (e) {
      aclType = null;
      aclTypeError = e instanceof ApiError ? e.message : message(e);
    } finally {
      aclTypeLoading = false;
    }
  }

  // Explicit migration only: the operator picks a target and must confirm; the
  // confirmation states the conversion limits and the planned rollback, and its
  // scope text matches the `recursive` value actually sent.
  async function migrateAclType() {
    if (!aclType || !migrateTarget) return;
    const dataset = aclType.dataset;
    const scope = migrateRecursive
      ? aclType.descendants.length > 0
        ? `This applies the new type as a local value on the dataset and all ${aclType.descendants.length} listed descendant dataset(s), and snapshots them.`
        : 'This applies the new type as a local value on the dataset and every descendant dataset (none are listed now, but any created before the change are included), and snapshots them.'
      : 'Only this dataset gets a local acltype value; inheriting (child) datasets still follow it because acltype is an inheritable ZFS property, but only this dataset is snapshotted.';
    const ok = await confirmAction({
      title: 'Change the dataset ACL type',
      message:
        `Convert “${aclType.dataset}” from acltype=${aclType.acltype} to ` +
        `acltype=${migrateTarget}? Existing POSIX ACL entries are NOT translated: ` +
        'the new type reinterprets them, and files may lose or change effective ' +
        'permissions. A rollback snapshot is taken first (its scope and the exact ' +
        'rollback command are shown after the change). Discarding newer snapshots ' +
        'is part of that rollback. ' +
        scope,
      confirmLabel: 'Migrate ACL type',
      tone: 'danger',
      typedConfirmation: aclType.dataset
    });
    if (!ok) return;
    migrateBusy = true;
    actionError = '';
    actionOk = '';
    // Do not clear `migrateResult` before the request: a refused retry must not
    // erase the snapshot/rollback of a migration that already happened (this
    // panel is the only place that command is shown). It is replaced only after
    // a successful response.
    try {
      const result = await api<{
        previousAcltype: string;
        acltype: string;
        snapshot: string;
        rollback: string;
        recursive: boolean;
        descendants: string[];
      }>('/api/shares/acl/type', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          path: aclType.path,
          target: migrateTarget,
          recursive: migrateRecursive,
          confirm: aclType.dataset
        })
      });
      migrateResult = result;
      actionOk = `Changed the ACL type of ${dataset} to ${result.acltype}.`;
      await loadAcl();
      await loadAclType();
    } catch (e) {
      actionError = e instanceof ApiError ? e.message : message(e);
    } finally {
      migrateBusy = false;
    }
  }

  // A preview is only valid for the selection that produced it. Any change to
  // the preset, groups, inheritance or scope clears it so the panel never shows
  // a stale result.
  let dryRunKey = '';
  $: currentDryRunKey = JSON.stringify([selectedPreset, [...selectedGroups].sort(), inherit, recursive]);
  $: if (currentDryRunKey !== dryRunKey) {
    dryRunKey = currentDryRunKey;
    dryRun = null;
    dryRunError = '';
  }

  onMount(async () => {
    await loadAcl();
    if (acl) await loadAclType();
    loadSupporting();
  });
</script>

<Modal title="Permissions — {share}" size="lg" {onClose}>
  {#if loading}
    <p class="text-sm text-gray-400">Loading the current ACL…</p>
  {:else if loadError}
    <div role="alert" class="callout callout-bad">{loadError}</div>
  {:else if acl}
    {#if actionError}
      <div role="alert" class="callout callout-bad mb-4">{actionError}</div>
    {/if}
    {#if actionOk}
      <div role="status" class="callout callout-ok mb-4">{actionOk}</div>
    {/if}

    {#if !acl.aclSupported}
      <div role="alert" class="callout callout-warn mb-4">
        {acl.aclSupportError}
      </div>
    {/if}

    <section class="mb-6">
      <h3 class="mb-2 text-sm font-semibold text-gray-300">Current ACL</h3>
      <p class="mb-2 break-all font-mono text-xs text-gray-500">{acl.path}</p>
      <div class="flex flex-wrap items-center gap-2 text-xs text-gray-400">
        <span class="badge badge-neutral">owner {acl.owner}</span>
        <span class="badge badge-neutral">group {acl.group}</span>
        <span class="badge badge-neutral">mode {acl.mode}</span>
        <span class="badge badge-neutral">acltype {acl.acltype}</span>
        <span class="badge badge-neutral">xattr {acl.xattr}</span>
      </div>
      <div class="mt-3 overflow-x-auto rounded border border-naslos-border bg-naslos-dark p-3">
        <table class="w-full text-left font-mono text-xs">
          <thead class="text-gray-500">
            <tr><th class="pr-4">entry</th><th>permissions</th></tr>
          </thead>
          <tbody>
            {#each acl.access as entry}
              <tr>
                <td class="pr-4 text-gray-300">{entryTag(entry)}</td>
                <td class="text-gray-400">{permLabel(entry.permissions)}</td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
      {#if (acl.default?.length ?? 0) > 0}
        <p class="mt-3 mb-1 text-xs font-semibold text-gray-300">Inherited (default) ACL</p>
        <div class="overflow-x-auto rounded border border-naslos-border bg-naslos-dark p-3">
          <table class="w-full text-left font-mono text-xs">
            <tbody>
              {#each acl.default ?? [] as entry}
                <tr>
                  <td class="pr-4 text-gray-300">default:{entryTag(entry)}</td>
                  <td class="text-gray-400">{permLabel(entry.permissions)}</td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
      {/if}
      {#if acl.extraGroups.length > 0}
        <p class="mt-2 text-xs text-gray-500">
          Extra groups:
          {acl.extraGroups.map(groupNameForGid).join(', ')}
        </p>
      {/if}
    </section>

    <section class="mb-6">
      <h3 class="mb-2 text-sm font-semibold text-gray-300">Preset</h3>
      <div class="grid gap-2 sm:grid-cols-2">
        {#each presets as preset (preset.id)}
          <label
            class="flex cursor-pointer items-start gap-2 rounded border p-3 text-sm transition-colors"
            class:border-naslos-link={selectedPreset === preset.id}
            class:border-naslos-border={selectedPreset !== preset.id}
          >
            <input
              type="radio"
              name="acl-preset"
              value={preset.id}
              checked={selectedPreset === preset.id}
              on:change={() => (selectedPreset = preset.id)}
              class="mt-1"
            />
            <span>
              <span class="flex items-center gap-2 font-medium">
                {preset.label}
                <code class="text-xs text-gray-500">{preset.mode}</code>
              </span>
              <span class="block text-xs text-gray-500">{preset.description}</span>
            </span>
          </label>
        {/each}
      </div>
      {#if acl.preset === undefined}
        <p class="mt-2 text-xs text-gray-500">
          The current ACL does not match a preset; choosing one replaces it.
        </p>
      {/if}
    </section>

    <section class="mb-6">
      <h3 class="mb-2 text-sm font-semibold text-gray-300">Groups</h3>
      <p class="mb-2 text-xs text-gray-500">
        Selected groups receive the preset's group permissions. Only LDAP groups can be chosen.
      </p>
      {#if groups.length === 0}
        <p class="text-xs text-gray-500">No LDAP groups available.</p>
      {:else}
        <div class="flex flex-wrap gap-2">
          {#each groups as group (group)}
            <button
              type="button"
              class="badge"
              class:badge-info={selectedGroups.includes(group)}
              class:badge-neutral={!selectedGroups.includes(group)}
              on:click={() => toggleGroup(group)}
            >
              {group}
            </button>
          {/each}
        </div>
      {/if}
    </section>

    <section class="mb-6 space-y-3">
      <h3 class="text-sm font-semibold text-gray-300">Inheritance &amp; scope</h3>
      {#if acl.isDirectory}
        <label class="flex items-start gap-2 text-sm">
          <input type="checkbox" bind:checked={inherit} class="mt-1" />
          <span>
            <span class="font-medium">Apply to new files (default ACL)</span>
            <span class="block text-xs text-gray-500">
              New files and folders created inside inherit this preset. Directories only.
            </span>
          </span>
        </label>
      {:else}
        <p class="text-xs text-gray-500">
          This path is a file; default (inherited) ACL entries apply to directories only.
        </p>
      {/if}
      <label class="flex items-start gap-2 text-sm">
        <input type="checkbox" bind:checked={recursive} class="mt-1" />
        <span>
          <span class="font-medium">Apply to existing files (recursive)</span>
          <span class="block text-xs text-gray-500">
            Change the ACL on every file and folder already under this path. Requires an explicit confirmation.
          </span>
        </span>
      </label>
    </section>

    <div class="mb-6 flex flex-wrap justify-end gap-2">
      <Button
        variant="secondary"
        on:click={previewDryRun}
        loading={dryRunBusy}
        disabled={!acl.aclSupported || !selectedPreset}
      >Preview changes</Button>
      <Button
        on:click={applyPreset}
        loading={saving}
        disabled={!acl.aclSupported || !selectedPreset}
      >Apply permissions</Button>
    </div>

    {#if dryRunError}
      <div role="alert" class="callout callout-bad mb-4">{dryRunError}</div>
    {/if}
    {#if dryRun}
      <section class="mb-6 rounded border border-naslos-border bg-naslos-dark p-3">
        <h3 class="mb-2 text-sm font-semibold text-gray-300">Preview (not applied)</h3>
        <p class="mb-2 text-xs text-gray-500">
          A dry run only: nothing was written and no audit entry was recorded.
        </p>
        <div class="flex flex-wrap items-center gap-2 text-xs text-gray-400">
          <span class="badge badge-neutral">preset {dryRun.preset ?? 'custom'}</span>
          <span class="badge badge-neutral">mode {dryRun.mode}</span>
        </div>
        <div class="mt-2 overflow-x-auto">
          <table class="w-full text-left font-mono text-xs">
            <tbody>
              {#each dryRun.access as entry}
                <tr>
                  <td class="pr-4 text-gray-300">{entryTag(entry)}</td>
                  <td class="text-gray-400">{permLabel(entry.permissions)}</td>
                </tr>
              {/each}
              {#each dryRun.default ?? [] as entry}
                <tr>
                  <td class="pr-4 text-gray-300">default:{entryTag(entry)}</td>
                  <td class="text-gray-400">{permLabel(entry.permissions)}</td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
      </section>
    {/if}

    <section class="mb-6 border-t border-naslos-border pt-6">
      <h3 class="mb-2 text-sm font-semibold text-gray-300">Dataset ACL type</h3>
      <p class="mb-2 text-xs text-gray-500">
        The POSIX ACL type this dataset stores. Changing it is explicit and can change how
        existing ACLs are interpreted; a snapshot is taken for rollback.
      </p>
      {#if aclTypeLoading}
        <p class="text-xs text-gray-400">Reading the dataset ACL type…</p>
      {:else if aclTypeError}
        <div role="alert" class="callout callout-warn">{aclTypeError}</div>
      {:else if aclType}
        <div class="flex flex-wrap items-center gap-2 text-xs text-gray-400">
          <span class="badge badge-neutral">dataset {aclType.dataset}</span>
          <span class="badge badge-neutral">acltype {aclType.acltype}</span>
          <span class="badge badge-neutral">xattr {aclType.xattr}</span>
          {#if aclType.descendants.length > 0}
            <span class="badge badge-neutral">{aclType.descendants.length} descendant dataset(s)</span>
          {/if}
        </div>
        {#if migrateOptions.length > 0}
          <div class="mt-3 flex flex-wrap items-end gap-2">
            <FormField label="Migrate to" id="acl-type-target">
              <select id="acl-type-target" class="input w-full" bind:value={migrateTarget}>
                {#each migrateOptions as target (target)}
                  <option value={target}>{target}</option>
                {/each}
              </select>
            </FormField>
            <Button
              variant="danger"
              on:click={migrateAclType}
              loading={migrateBusy}
              disabled={!migrateTarget}
            >Migrate ACL type</Button>
          </div>
          <label class="mt-3 flex items-start gap-2 text-sm">
            <input type="checkbox" bind:checked={migrateRecursive} class="mt-1" />
            <span>
              <span class="font-medium">Also change descendant datasets (recursive)</span>
              <span class="block text-xs text-gray-500">
                {#if aclType.descendants.length > 0}
                  Apply the new type as a local value on the dataset and {aclType.descendants.length} listed descendant dataset(s), and snapshot them.
                {:else}
                  Apply the new type as a local value on the dataset and every descendant dataset (none are listed now, but any created before the change are included), and snapshot them.
                {/if}
                A non-recursive change still affects inheriting descendants' effective type, but only this dataset is snapshotted.
              </span>
            </span>
          </label>
          {#if migrateResult}
            <div class="mt-4 rounded border border-naslos-border bg-naslos-surface-raised p-3 text-xs">
              <h4 class="mb-2 font-semibold text-gray-300">Migration applied — keep this to roll back</h4>
              <p class="mb-1 text-gray-400">
                Dataset <code>{aclType.dataset}</code>: <code>{migrateResult.previousAcltype}</code> →
                <code>{migrateResult.acltype}</code>
                {#if migrateResult.recursive && migrateResult.descendants.length > 0}
                  (and {migrateResult.descendants.length} descendant dataset(s))
                {/if}
              </p>
              {#if migrateResult.snapshot}
                <p class="mb-1 text-gray-400">Snapshot: <code>{migrateResult.snapshot}</code></p>
                <p class="mb-1 text-gray-400">Rollback (run in order):</p>
                <pre class="overflow-x-auto rounded bg-naslos-dark p-2 font-mono text-gray-300 select-all whitespace-pre-wrap">{rollbackCommands(migrateResult.rollback).join('\n')}</pre>
                <p class="mt-1 text-gray-500">
                  Each <code>zfs rollback -r</code> destroys newer snapshots on that dataset and discards writes made after the migration snapshot; datasets created after it are not removed.
                </p>
              {:else}
                <div role="alert" class="callout callout-warn mt-1">
                  No snapshot was taken, so there is no automatic rollback. Set the type back with
                  <code>zfs set acltype={migrateResult.previousAcltype} {aclType.dataset}</code>
                  and restore the ACL entries with the editor.
                </div>
              {/if}
            </div>
          {/if}
        {:else}
          <p class="mt-2 text-xs text-gray-500">No other target is offered for this dataset.</p>
        {/if}
      {:else}
        <p class="text-xs text-gray-500">The dataset ACL type is unavailable.</p>
      {/if}
    </section>

    <section class="border-t border-naslos-border pt-6">
      <h3 class="mb-2 text-sm font-semibold text-gray-300">Effective access</h3>
      <p class="mb-3 text-xs text-gray-500">
        Check what a user can actually do. The share-level allow-list is consulted before the filesystem ACL.
      </p>
      <div class="flex flex-wrap items-end gap-2">
        <FormField label="User" id="acl-preview-user">
          <select id="acl-preview-user" class="input w-full" bind:value={previewUser} on:change={runPreview}>
            <option value="">Choose a user…</option>
            {#each users as user (user)}
              <option value={user}>{user}</option>
            {/each}
          </select>
        </FormField>
        <Button variant="secondary" on:click={runPreview} loading={previewBusy} disabled={!previewUser}>
          Check access
        </Button>
      </div>

      {#if previewError}
        <div role="alert" class="callout callout-bad mt-3">{previewError}</div>
      {/if}

      {#if preview}
        <div class="mt-4 space-y-2">
          <p class="text-sm">
            {#if preview.allowed}
              <span class="badge badge-ok">Allowed</span>
            {:else}
              <span class="badge badge-bad">Denied</span>
            {/if}
            <span class="ml-2 text-gray-400">
              uid {preview.uid} · ACL permission {preview.aclPermission}
            </span>
          </p>
          {#each preview.layers as layer (layer.layer)}
            <div class="flex items-start gap-2 rounded border border-naslos-border p-2 text-xs">
              <span class={layer.grants ? 'text-green-400' : 'text-red-400'}>
                <Icon name={layer.grants ? 'check' : 'x'} size={14} />
              </span>
              <div>
                <span class="font-medium uppercase tracking-wide text-gray-400">{layer.layer} layer</span>
                <p class="text-gray-500">{layer.reason}</p>
              </div>
            </div>
          {/each}
          <p class="text-xs text-gray-500">
            {#if preview.decidedBy === 'share'}
              The share-level access list denies this user; the filesystem ACL is never reached.
            {:else if preview.decidedBy === 'acl'}
              The share admits this user, but the filesystem ACL grants nothing.
            {:else}
              Both layers allow this user's access.
            {/if}
          </p>
        </div>
      {/if}
    </section>
  {:else}
    <p class="text-sm text-gray-400">The share has no ACL to show.</p>
  {/if}

  <div class="mt-6 flex justify-end">
    <Button variant="secondary" on:click={onClose}>Close</Button>
  </div>
</Modal>
