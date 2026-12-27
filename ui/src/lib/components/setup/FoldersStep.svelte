<script lang="ts">
  import { createEventDispatcher, onMount } from 'svelte';
  import { api, ApiError } from '$lib/api';
  import {
    formatUtcRunAtInTimezone,
    normalizeComparableTimezone
  } from '$lib/easy/timezone';
  import Button from '../Button.svelte';
  import FormField from '../FormField.svelte';
  import Icon from '../Icon.svelte';
  import StepActions from './StepActions.svelte';

  type PermissionPreset = 'private' | 'group-read' | 'group-write';

  interface FolderPreset {
    id: string;
    label: string;
    detail: string;
    name: string;
    preset: PermissionPreset;
    timeMachine: boolean;
    keepVersions: boolean;
  }

  const PRESETS: FolderPreset[] = [
    {
      id: 'documents',
      label: 'Documents',
      detail: 'Text documents and spreadsheets, with versions kept daily.',
      name: 'Documents',
      preset: 'group-write',
      timeMachine: false,
      keepVersions: true
    },
    {
      id: 'photos',
      label: 'Photos',
      detail: 'Pictures from phones and cameras, with versions kept daily.',
      name: 'Photos',
      preset: 'group-write',
      timeMachine: false,
      keepVersions: true
    },
    {
      id: 'media',
      label: 'Media',
      detail: 'Music, films and recordings the household can read.',
      name: 'Media',
      preset: 'group-read',
      timeMachine: false,
      keepVersions: false
    },
    {
      id: 'backups',
      label: 'Backups',
      detail: 'Copies of important files that only you can open.',
      name: 'Backups',
      preset: 'private',
      timeMachine: false,
      keepVersions: true
    },
    {
      id: 'timemachine',
      label: 'Time Machine',
      detail: 'Mac backups over the network.',
      name: 'TimeMachine',
      preset: 'group-write',
      timeMachine: true,
      keepVersions: false
    }
  ];

  interface FolderView {
    name?: string;
  }

  interface FoldersResponse {
    folders?: FolderView[];
  }

  const dispatch = createEventDispatcher<{ next: void; back: void; skip: void; working: boolean }>();

  let loading = true;
  let loadError = '';
  let foldersError = '';
  let foldersLoading = false;
  let pools: string[] = [];
  let pool = '';
  let existing = new Set<string>();
  let timezone = '';
  let selected = new Set<string>(['documents', 'photos', 'media']);
  let creating = false;
  let createError = '';
  let results: Record<string, { status: 'created' | 'error' | 'exists'; message?: string }> = {};

  function applyFolders(folderData: FoldersResponse) {
    existing = new Set(
      (Array.isArray(folderData?.folders) ? folderData.folders : [])
        .map((folder) => folder?.name ?? '')
        .filter(Boolean)
    );
    const nextResults: typeof results = {};
    for (const preset of PRESETS) {
      if (results[preset.id]?.status === 'created') {
        nextResults[preset.id] = results[preset.id];
      } else if (existing.has(preset.name)) {
        nextResults[preset.id] = { status: 'exists' };
      }
    }
    results = nextResults;
  }

  async function loadFolders() {
    foldersLoading = true;
    try {
      const folderData = await api<FoldersResponse>('/api/folders');
      applyFolders(folderData);
      foldersError = '';
    } catch (e) {
      foldersError =
        e instanceof ApiError
          ? `Could not load existing folders: ${e.message}`
          : 'Could not load existing folders. Check the API connection.';
    } finally {
      foldersLoading = false;
    }
  }

  async function load() {
    loading = true;
    loadError = '';
    foldersError = '';
    foldersLoading = true;
    const [poolResult, folderResult] = await Promise.allSettled([
      api<Array<{ name?: string }>>('/api/volumes/zfs'),
      api<FoldersResponse>('/api/folders')
    ]);
    if (poolResult.status === 'fulfilled') {
      const poolData = poolResult.value;
      pools = (Array.isArray(poolData) ? poolData : [])
        .map((entry) => entry?.name ?? '')
        .filter(Boolean);
      if (!pool && pools.length > 0) pool = pools[0];
    } else {
      pools = [];
      const e = poolResult.reason;
      loadError =
        e instanceof ApiError
          ? e.message
          : 'Could not load storage pools. Check the API connection.';
    }
    if (folderResult.status === 'fulfilled') {
      applyFolders(folderResult.value);
      foldersError = '';
    } else {
      existing = new Set();
      const e = folderResult.reason;
      foldersError =
        e instanceof ApiError
          ? `Could not load existing folders: ${e.message}`
          : 'Could not load existing folders. Check the API connection.';
    }
    foldersLoading = false;
    loading = false;
    try {
      const settings = await api<{ server?: { timezone?: string } }>('/api/system/settings');
      timezone = normalizeComparableTimezone(settings?.server?.timezone ?? '');
    } catch {
      timezone = 'UTC';
    }
  }

  function toggle(id: string) {
    if (selected.has(id)) selected.delete(id);
    else selected.add(id);
    selected = new Set(selected);
  }

  function selectAllPresets() {
    selected = new Set(PRESETS.map((entry) => entry.id));
  }

  async function createSelected() {
    if (creating) return;
    createError = '';
    if (!pool) {
      createError = pools.length === 0 ? 'No storage pool is available yet.' : 'Choose a storage pool.';
      return;
    }
    const chosen = PRESETS.filter((preset) => selected.has(preset.id));
    if (chosen.length === 0) {
      createError = 'Choose at least one folder to create.';
      return;
    }
    creating = true;
    dispatch('working', true);
    const chosenPool = pool;
    let failed = 0;
    try {
      for (const preset of chosen) {
        if (existing.has(preset.name)) continue;
        try {
          await api('/api/folders', {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({
              name: preset.name,
              pool: chosenPool,
              preset: preset.preset,
              timeMachine: preset.timeMachine,
              keepVersions: preset.keepVersions
            })
          });
          existing.add(preset.name);
          results = { ...results, [preset.id]: { status: 'created' } };
        } catch (e) {
          failed += 1;
          results = {
            ...results,
            [preset.id]: {
              status: 'error',
              message: e instanceof Error ? e.message : String(e)
            }
          };
        }
      }
      if (failed > 0) createError = 'Some folders could not be created. See the message below.';
    } finally {
      creating = false;
      dispatch('working', false);
    }
  }

  onMount(load);

  $: versionLocal = formatUtcRunAtInTimezone('02:00', timezone || 'UTC');
  $: versionDetail = `Keep versions saves a daily snapshot at 02:00 UTC${
    (timezone || 'UTC') !== 'UTC' ? ` (${versionLocal} in ${timezone})` : ''
  } and keeps the newest 7.`;
</script>

<div>
  <p class="mb-5 text-sm text-gray-400">
    Folders are the easy way to share storage. Each one gets a dataset, an SMB share, household
    permissions and optional daily versions. You can change or add more later.
  </p>

  {#if loading}
    <p class="text-sm text-gray-400" role="status" aria-busy="true">Loading storage pools…</p>
  {:else}
    {#if loadError}
      <div role="alert" class="callout callout-bad mb-4 flex flex-wrap items-center justify-between gap-2">
        <span>{loadError}</span>
        <Button variant="secondary" size="sm" on:click={load}>Retry</Button>
      </div>
    {/if}
    {#if foldersError}
      <div
        role="alert"
        class="callout callout-bad mb-4 flex flex-wrap items-center justify-between gap-2"
        data-testid="setup-folders-error"
      >
        <span>{foldersError}</span>
        <Button
          variant="secondary"
          size="sm"
          loading={foldersLoading}
          disabled={foldersLoading}
          on:click={loadFolders}>Retry folder list</Button
        >
      </div>
    {/if}
    {#if loadError}
      <!-- The pool load error above is the actionable state. -->
    {:else if pools.length === 0}
      <div class="callout callout-warn">
        No storage pool exists yet, so there is nowhere to create folders. Finish storage first, or
        skip this step and create folders later.
      </div>
    {:else}
      {#if createError}
        <div role="alert" class="callout callout-bad mb-4">{createError}</div>
      {/if}

      <FormField label="Storage pool" id="setup-folders-pool" hint="Where the new folders are created.">
        <select id="setup-folders-pool" class="input w-full" bind:value={pool} disabled={creating}>
          {#each pools as name (name)}
            <option value={name}>{name}</option>
          {/each}
        </select>
      </FormField>

    <fieldset class="mt-4">
      <legend class="label">Choose folders to create</legend>
      <div class="space-y-2">
        {#each PRESETS as preset (preset.id)}
          {@const state = results[preset.id]}
          <label
            class="flex cursor-pointer items-start gap-3 rounded-lg border border-naslos-border bg-naslos-dark p-3"
          >
            <input
              type="checkbox"
              class="mt-1 h-4 w-4 rounded"
              checked={selected.has(preset.id)}
              disabled={creating || state?.status === 'exists' || state?.status === 'created'}
              on:change={() => toggle(preset.id)}
            />
            <span class="min-w-0 flex-1">
              <span class="flex flex-wrap items-center gap-2 text-sm font-medium">
                <Icon name="folder" size={16} />
                {preset.label}
                {#if preset.keepVersions}
                  <span class="badge badge-ok">Keep versions</span>
                {/if}
                {#if preset.timeMachine}
                  <span class="badge badge-info">Time Machine</span>
                {/if}
                {#if state?.status === 'created' || state?.status === 'exists'}
                  <span class="badge badge-ok">{state.status === 'exists' ? 'Already exists' : 'Created'}</span>
                {:else if state?.status === 'error'}
                  <span class="badge badge-bad">Not created</span>
                {/if}
              </span>
              <span class="mt-1 block text-xs text-gray-400">{preset.detail}</span>
              {#if state?.status === 'error' && state.message}
                <span class="mt-1 block text-xs text-red-300" role="alert">{state.message}</span>
              {/if}
            </span>
          </label>
        {/each}
      </div>
    </fieldset>

    <p class="mt-3 text-xs text-gray-500">{versionDetail}</p>

      <div class="mt-4 flex flex-wrap items-center gap-3">
        <Button
          variant="secondary"
          loading={creating}
          disabled={creating || foldersLoading || Boolean(foldersError)}
          on:click={createSelected}
        >
          Create selected folders
        </Button>
        <button type="button" class="text-sm text-naslos-link hover:underline" on:click={selectAllPresets}>
          Select all
        </button>
      </div>
    {/if}
  {/if}

  <StepActions
    skippable
    busy={creating}
    nextLabel="Continue"
    on:back={() => dispatch('back')}
    on:next={() => dispatch('next')}
    on:skip={() => dispatch('skip')}
  />
</div>
