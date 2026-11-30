<script lang="ts">
  // Separate log (SLOG/ZIL) vdev (FR-STO-15). A pool has at most one `logs`
  // group; a plain log disk can be removed while idle, while a mirrored log is
  // replaced (never removed wholesale). The card states that a lost SLOG only
  // costs write performance, not data: the ZIL falls back to the main pool.
  import { createEventDispatcher } from 'svelte';
  import Button from '$lib/components/Button.svelte';
  import StatusBadge from '$lib/components/StatusBadge.svelte';

  interface LogVdev {
    name: string;
    state: string;
    read?: string;
    write?: string;
    cksum?: string;
    devices?: Array<{ name: string; state: string }>;
  }

  export let logs: LogVdev[] = [];
  export let poolName = '';
  export let busy = false;

  export let onAdd: () => void = () => {};

  const dispatch = createEventDispatcher<{ remove: LogVdev }>();

  // A whole `mirror-N` log group is replaced, not removed; only a plain log
  // disk is removable from this card.
  function mirrored(log: LogVdev): boolean {
    return log.name.toLowerCase().startsWith('mirror');
  }

  function leaves(log: LogVdev): string {
    const disks = (log.devices ?? []).map((child) => child.name);
    return disks.length > 0 ? disks.join(', ') : '—';
  }
</script>

<div class="card mt-6" data-testid="pool-logs-card">
  <div class="mb-4 flex flex-wrap items-center justify-between gap-2">
    <h2 class="text-xl font-bold">Separate log (SLOG)</h2>
    <Button variant="secondary" size="sm" disabled={logs.length > 0} on:click={onAdd}>
      Add SLOG Vdev
    </Button>
  </div>
  <p class="mb-3 text-xs text-gray-500">
    A separate log (ZIL/SLOG) device absorbs synchronous writes. Losing it costs write
    performance, not data: ZFS falls back to the pool's main vdevs. A pool has
    <strong>only one</strong> logs group, and a mirrored log is replaced with
    <code class="font-mono text-xs">zpool replace</code>, not removed.
  </p>

  {#if logs.length === 0}
    <p class="text-sm text-gray-400">No separate log vdev in {poolName || 'this pool'}.</p>
  {:else}
    <div class="space-y-2">
      {#each logs as log (log.name)}
        <div class="flex flex-wrap items-center justify-between gap-2 rounded-lg bg-naslos-dark p-3">
          <div class="flex items-center gap-3">
            <span class="font-mono font-medium">{log.name}</span>
            <StatusBadge state={log.state} unknownTone="bad" />
            {#if mirrored(log)}
              <span class="text-xs text-gray-400">mirror of {leaves(log)}</span>
            {:else}
              <span class="text-xs text-gray-400">log device</span>
            {/if}
          </div>
          <Button
            variant="danger"
            size="sm"
            disabled={busy || mirrored(log)}
            title={mirrored(log) ? 'A mirrored log is replaced, not removed' : undefined}
            on:click={() => dispatch('remove', log)}
          >
            Remove log vdev
          </Button>
        </div>
      {/each}
    </div>
  {/if}
</div>
