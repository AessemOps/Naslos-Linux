<script lang="ts">
  import { createEventDispatcher, onMount } from 'svelte';
  import { api, ApiError } from '$lib/api';

  interface SettingsResponse {
    buddy: {
      receiveEnabled: boolean;
      receiveDataset: string;
      receivePath: string;
      configured: boolean;
      poolHostRoot: string;
    };
  }

  interface ZfsDataset {
    name: string;
    mountpoint: string;
    mounted: boolean;
    encryption?: string;
  }

  const dispatch = createEventDispatcher<{ changed: void }>();

  let loading = true;
  let saving = false;
  let error = '';
  let saved = '';

  let enabled = false;
  let dataset = '';
  let currentPath = '';
  let poolRoot = '/var/mnt';
  let datasets: ZfsDataset[] = [];

  $: eligible = datasets
    .filter(
      (d) =>
        d.mounted &&
        d.name.includes('/') &&
        d.mountpoint.startsWith(poolRoot + '/') &&
        (!d.encryption || d.encryption === 'off')
    )
    .sort((a, b) => a.name.localeCompare(b.name));

  function message(e: unknown, fallback: string): string {
    return e instanceof ApiError ? e.message : fallback;
  }

  async function load() {
    loading = true;
    error = '';
    try {
      const [settings, list] = await Promise.all([
        api<SettingsResponse>('/api/system/settings'),
        api<ZfsDataset[]>('/api/datasets')
      ]);
      enabled = settings.buddy.receiveEnabled;
      dataset = settings.buddy.receiveDataset;
      currentPath = settings.buddy.receivePath;
      poolRoot = settings.buddy.poolHostRoot || '/var/mnt';
      datasets = Array.isArray(list) ? list : [];
    } catch (e) {
      error = message(e, 'Failed to load node settings');
    } finally {
      loading = false;
    }
  }

  async function save() {
    saving = true;
    error = '';
    saved = '';
    try {
      const body = { buddy: { receiveEnabled: enabled, receiveDataset: dataset } };
      const settings = await api<SettingsResponse>('/api/system/settings', {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(body)
      });
      enabled = settings.buddy.receiveEnabled;
      dataset = settings.buddy.receiveDataset;
      currentPath = settings.buddy.receivePath;
      saved = enabled ? 'Buddy receive enabled.' : 'Buddy receive disabled.';
      dispatch('changed');
    } catch (e) {
      error = message(e, 'Failed to save node settings');
    } finally {
      saving = false;
    }
  }

  onMount(load);
</script>

<div class="card">
  <h2 class="mb-2 text-lg font-bold">Receive settings</h2>
  <p class="mb-3 text-sm text-gray-400">
    Choose an existing, mounted, unencrypted dataset for backups pushed by other
    Naslos nodes. The API validates it through the agent; nothing outside the
    selected dataset can be written.
  </p>

  {#if loading}
    <p class="text-sm text-gray-500">Loading receive settings…</p>
  {:else}
    {#if error}
      <p class="mb-3 text-sm text-red-400" role="alert">{error}</p>
    {/if}
    {#if saved}
      <p class="mb-3 text-sm text-green-400" role="status">{saved}</p>
    {/if}

    <label class="mb-3 flex items-center gap-2 text-sm">
      <input type="checkbox" bind:checked={enabled} />
      Enable Buddy receive on this instance
    </label>

    <label class="mb-3 block text-sm">
      <span class="mb-1 block text-gray-400">Receive dataset</span>
      <select class="input w-full" bind:value={dataset} disabled={!enabled}>
        <option value="">Select a mounted dataset…</option>
        {#each eligible as option (option.name)}
          <option value={option.name}>{option.name}</option>
        {/each}
      </select>
    </label>

    {#if enabled && dataset && !eligible.some((d) => d.name === dataset)}
      <p class="mb-3 text-sm text-amber-400">
        The saved dataset <code class="font-mono">{dataset}</code> is not currently
        mounted, unencrypted and under {poolRoot}. It stays saved, but receive
        answers 503 until it is available again.
      </p>
    {/if}

    {#if currentPath}
      <p class="mb-3 text-xs text-gray-500">
        Receiving into <code class="font-mono">{currentPath}</code>
      </p>
    {/if}

    <button class="btn" on:click={save} disabled={saving || (enabled && !dataset)}>
      {saving ? 'Saving…' : 'Save'}
    </button>
  {/if}
</div>
