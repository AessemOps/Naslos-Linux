<script lang="ts">
  // Separate log (SLOG/ZIL) vdev (FR-STO-15/16). A pool has at most one `logs`
  // group; a plain log disk can be removed while idle, while a mirrored log is
  // serviced member-by-member (Replace a failed leg, Offline/Online) — never
  // removed wholesale. The card states that a lost SLOG only costs write
  // performance, not data: the ZIL falls back to the main pool.
  import { createEventDispatcher } from 'svelte';
  import Button from '$lib/components/Button.svelte';
  import StatusBadge from '$lib/components/StatusBadge.svelte';

  interface LogMember {
    name: string;
    state: string;
  }

  interface LogVdev {
    name: string;
    state: string;
    read?: string;
    write?: string;
    cksum?: string;
    devices?: LogMember[];
  }

  export let logs: LogVdev[] = [];
  export let poolName = '';
  export let busy = false;
  export let onAdd: () => void = () => {};
  /// A per-member vdev action (replace/offline/online), routed to the same
  /// modal as the data tree (FR-STO-16).
  export let onAction: (action: string, device: string, vdev: string) => void = () => {};

  const dispatch = createEventDispatcher<{ remove: LogVdev }>();

  // A whole `mirror-N` log group is serviced per member; only a plain log
  // disk is removable from this card.
  function mirrored(log: LogVdev): boolean {
    return log.name.toLowerCase().startsWith('mirror');
  }

  // The disk rows of a log: a mirrored log's legs, or the plain disk itself.
  function members(log: LogVdev): LogMember[] {
    return log.devices && log.devices.length > 0
      ? log.devices
      : [{ name: log.name, state: log.state }];
  }

  function replaceable(state: string): boolean {
    return ['FAULTED', 'UNAVAIL', 'REMOVED', 'DEGRADED', 'OFFLINE'].includes(
      state.toUpperCase()
    );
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
    <strong>only one</strong> logs group. A mirrored log is serviced member-by-member
    (<strong>Replace disk</strong> / <strong>Offline</strong>), never removed wholesale.
  </p>

  {#if logs.length === 0}
    <p class="text-sm text-gray-400">No separate log vdev in {poolName || 'this pool'}.</p>
  {:else}
    <div class="space-y-2">
      {#each logs as log (log.name)}
        <div class="rounded-lg bg-naslos-dark p-3">
          <div class="flex flex-wrap items-center justify-between gap-2">
            <div class="flex items-center gap-3">
              <span class="font-mono font-medium">{log.name}</span>
              <StatusBadge state={log.state} unknownTone="bad" />
              {#if mirrored(log)}
                <span class="text-xs text-gray-400">mirrored log</span>
              {:else}
                <span class="text-xs text-gray-400">log device</span>
              {/if}
            </div>
            {#if !mirrored(log)}
              <Button
                variant="danger"
                size="sm"
                disabled={busy}
                on:click={() => dispatch('remove', log)}
              >
                Remove log vdev
              </Button>
            {/if}
          </div>
          {#if mirrored(log)}
            <div class="mt-2 space-y-1 border-l-2 border-naslos-border pl-2">
              {#each members(log) as member (member.name)}
                <div class="flex flex-wrap items-center justify-between gap-2 rounded bg-naslos-surface p-2">
                  <div class="flex items-center gap-2">
                    <span class="font-mono text-sm">{member.name}</span>
                    <StatusBadge state={member.state} />
                  </div>
                  <div class="flex flex-wrap items-center gap-2">
                    {#if replaceable(member.state)}
                      <Button
                        variant="danger"
                        size="sm"
                        disabled={busy}
                        on:click={() => onAction('replace', member.name, log.name)}
                      >
                        Replace disk
                      </Button>
                    {/if}
                    {#if member.state.toUpperCase() === 'ONLINE'}
                      <Button
                        variant="secondary"
                        size="sm"
                        disabled={busy}
                        on:click={() => onAction('offline', member.name, log.name)}
                      >
                        Offline
                      </Button>
                    {:else if member.state.toUpperCase() === 'OFFLINE'}
                      <Button
                        variant="primary"
                        size="sm"
                        disabled={busy}
                        on:click={() => onAction('online', member.name, log.name)}
                      >
                        Online
                      </Button>
                    {/if}
                  </div>
                </div>
              {/each}
            </div>
          {/if}
        </div>
      {/each}
    </div>
  {/if}
</div>
