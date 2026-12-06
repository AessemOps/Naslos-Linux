<script lang="ts">
  // Dashboard UPS card (FR-UPS-02). Reads the secret-free status endpoint, so
  // it carries no host, port or credential. It hides itself when the UPS client
  // is not configured, so a node without a UPS has no empty card.
  import { onDestroy, onMount } from 'svelte';
  import { api, ApiError } from '$lib/api';
  import { confirmAction } from '$lib/stores/confirm';
  import type { UpsStatus } from './types';

  let status: UpsStatus | null = null;
  let error = '';
  let timer: ReturnType<typeof setInterval> | undefined;
  let cancelling = false;

  async function cancel() {
    if (
      !(await confirmAction({
        title: 'Cancel UPS shutdown',
        message: 'Stop the shutdown sequence and restore the VMs and apps it stopped?',
        confirmLabel: 'Cancel shutdown',
        tone: 'danger'
      }))
    )
      return;
    cancelling = true;
    try {
      await api('/api/system/ups/cancel', { method: 'POST' });
      await load();
    } catch (e) {
      error = e instanceof ApiError ? e.message : 'Failed to cancel the shutdown';
    } finally {
      cancelling = false;
    }
  }

  function formatRuntime(seconds?: number | null): string {
    if (seconds == null) return '—';
    const mins = Math.floor(seconds / 60);
    if (mins >= 60) {
      const h = Math.floor(mins / 60);
      return `${h}h ${mins % 60}m`;
    }
    return `${mins}m`;
  }

  async function load() {
    try {
      status = await api<UpsStatus>('/api/system/ups/status');
      error = '';
    } catch (e) {
      error = e instanceof ApiError ? e.message : 'Failed to read UPS status';
    }
  }

  onMount(() => {
    load();
    timer = setInterval(load, 15000);
  });
  onDestroy(() => {
    if (timer) clearInterval(timer);
  });

  $: tone =
    status?.phase === 'shutting-down'
      ? 'callout callout-bad'
      : status?.onBattery
        ? 'callout callout-warn'
        : 'callout';
</script>

{#if error}
  <section class="card" aria-labelledby="dashboard-ups">
    <h2 id="dashboard-ups" class="mb-2 text-lg font-bold">UPS</h2>
    <p class="text-sm text-gray-500">{error}</p>
  </section>
{:else if status && (status.enabled || status.configured)}
  <section class="card" aria-labelledby="dashboard-ups">
    <h2 id="dashboard-ups" class="mb-3 text-lg font-bold">UPS</h2>
    <div class="{tone} flex flex-wrap items-center justify-between gap-3" role="status">
      <div class="flex items-center gap-2">
        <span
          class="inline-block h-2.5 w-2.5 rounded-full {status.connected
            ? status.onBattery
              ? 'bg-amber-400'
              : 'bg-green-500'
            : 'bg-red-500'}"
        ></span>
        <span class="text-sm font-medium">
          {#if !status.connected}
            Not connected
          {:else if status.phase === 'shutting-down'}
            Shutting down
          {:else}
            {status.status || 'unknown'}
          {/if}
        </span>
        {#if status.upsName}
          <span class="text-xs text-gray-500">{status.upsName}</span>
        {/if}
      </div>
      <div class="flex gap-4 text-sm">
        <span>Charge <strong>{status.batteryPercent != null ? `${status.batteryPercent}%` : '—'}</strong></span>
        <span>Runtime <strong>{formatRuntime(status.runtimeSeconds)}</strong></span>
      </div>
    </div>
    {#if status.shuttingDown}
      <div class="mt-3 flex flex-wrap items-center gap-2">
        <button class="btn" on:click={cancel} disabled={cancelling}>
          {cancelling ? 'Cancelling…' : 'Cancel shutdown'}
        </button>
        <span class="text-xs text-gray-400">Stops the shutdown and restores VMs and apps.</span>
      </div>
    {/if}
    {#if status.lastError}
      <p class="mt-2 text-xs text-red-400">{status.lastError}</p>
    {/if}
  </section>
{/if}
