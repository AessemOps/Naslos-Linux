<script lang="ts">
  import { onMount } from 'svelte';
  import { api } from '$lib/api';
  import Button from '$lib/components/Button.svelte';
  import StatusBadge from '$lib/components/StatusBadge.svelte';
  import { userRole } from '$lib/stores/shell';

  interface SharesStatus {
    revision: string;
    shareCount: number;
    agent: Record<string, unknown> | null;
    agentError?: string;
  }

  let status: SharesStatus | null = null;
  let loading = true;
  let loadError = '';
  let applying = false;
  let applyMessage = '';
  let applyError = '';

  let previewKind: '' | 'samba' | 'nfs' = '';
  let previewText = '';
  let previewLoading = false;

  $: canApply = $userRole === 'admin' || $userRole === 'operator';

  async function loadStatus() {
    loading = true;
    loadError = '';
    try {
      status = await api<SharesStatus>('/api/shares/status');
    } catch (e) {
      loadError = e instanceof Error ? e.message : String(e);
    } finally {
      loading = false;
    }
  }

  async function applyNow() {
    applying = true;
    applyError = '';
    applyMessage = '';
    try {
      await api('/api/shares/apply', { method: 'POST' });
      applyMessage = 'Share configuration applied to Samba and NFS daemons.';
      await loadStatus();
    } catch (e) {
      applyError = e instanceof Error ? e.message : String(e);
    } finally {
      applying = false;
    }
  }

  async function togglePreview(kind: 'samba' | 'nfs') {
    if (previewKind === kind) {
      previewKind = '';
      previewText = '';
      return;
    }
    previewKind = kind;
    previewLoading = true;
    previewText = '';
    try {
      const res = await fetch(`/api/shares/config/${kind}`, {
        headers: { Accept: 'text/plain' }
      });
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      previewText = await res.text();
    } catch (e) {
      previewText = `Failed to load ${kind} config: ${e instanceof Error ? e.message : String(e)}`;
    } finally {
      previewLoading = false;
    }
  }

  onMount(loadStatus);
</script>

<section class="card mb-4" aria-labelledby="share-daemon-status-heading">
  <div class="flex flex-wrap items-center justify-between gap-3">
    <div class="flex flex-wrap items-center gap-3">
      <h2 id="share-daemon-status-heading" class="text-sm font-bold">SMB / NFS Daemons</h2>
      {#if loading}
        <span class="text-xs text-gray-400">Checking…</span>
      {:else if loadError}
        <StatusBadge tone="bad" label="unavailable" />
      {:else if status}
        <StatusBadge
          tone={status.agentError ? 'warn' : 'ok'}
          label={status.agentError ? 'degraded' : 'synced'}
        />
        <span class="font-mono text-xs text-gray-400">
          rev {status.revision ? status.revision.slice(0, 12) : '—'} · {status.shareCount} share{status.shareCount === 1 ? '' : 's'}
        </span>
      {/if}
    </div>

    <div class="flex flex-wrap gap-2">
      <Button variant="secondary" size="sm" on:click={() => togglePreview('samba')}>
        {previewKind === 'samba' ? 'Hide smb.conf' : 'Preview smb.conf'}
      </Button>
      <Button variant="secondary" size="sm" on:click={() => togglePreview('nfs')}>
        {previewKind === 'nfs' ? 'Hide NFS exports' : 'Preview NFS exports'}
      </Button>
      {#if canApply}
        <Button variant="primary" size="sm" disabled={applying} on:click={applyNow}>
          {applying ? 'Applying…' : 'Apply Now'}
        </Button>
      {/if}
    </div>
  </div>

  {#if status?.agentError}
    <p class="mt-2 text-xs text-amber-300">Agent reported: {status.agentError}</p>
  {/if}
  {#if applyError}
    <div class="callout callout-bad mt-3" role="alert">
      <p class="text-sm">{applyError}</p>
    </div>
  {:else if applyMessage}
    <div class="callout callout-ok mt-3" role="status">
      <p class="text-sm">{applyMessage}</p>
    </div>
  {/if}

  {#if previewKind}
    <div class="mt-3 rounded-lg border border-naslos-border bg-naslos-dark/80 p-3">
      <p class="mb-2 text-xs font-semibold uppercase tracking-wide text-gray-400">
        {previewKind === 'samba' ? 'Generated smb.conf' : 'Generated NFS-Ganesha exports'}
      </p>
      {#if previewLoading}
        <p class="text-xs text-gray-400">Loading config preview…</p>
      {:else}
        <pre class="max-h-72 overflow-auto whitespace-pre-wrap font-mono text-xs text-gray-200">{previewText}</pre>
      {/if}
    </div>
  {/if}
</section>
