<script lang="ts">
  // Hot spares (FR-STO-13). A spare is listed with its state so an operator
  // can remove an idle one. Talos ships the ZED binary but starts no ZED
  // service; auto-activation is done by the API health watcher only when the
  // pool opted in (`naslos:spare-autoreplace=on`), which the toggle below
  // controls.
  import { createEventDispatcher } from 'svelte';
  import Button from '$lib/components/Button.svelte';

  interface Spare {
    name: string;
    state: string;
  }

  export let spares: Spare[] = [];
  export let poolName = '';
  export let busy = false;
  // The pool's auto-replace opt-in, or `null` until it is loaded.
  export let autoReplace: boolean | null = null;
  // True while the toggle's PUT is in flight.
  export let autoReplaceBusy = false;

  export let onAdd: () => void = () => {};

  const dispatch = createEventDispatcher<{ remove: Spare; autoReplace: boolean }>();

  function inUse(spare: Spare): boolean {
    return spare.state.toUpperCase() === 'INUSE';
  }
</script>

<div class="card mt-6">
  <div class="mb-4 flex flex-wrap items-center justify-between gap-2">
    <h2 class="text-xl font-bold">Hot spares</h2>
    <Button variant="secondary" size="sm" on:click={onAdd}>Add Hot Spare</Button>
  </div>

  <div class="mb-3 flex flex-wrap items-center justify-between gap-3 rounded-lg bg-naslos-dark p-3">
    <div>
      <div class="font-medium">Auto-replace failed disks</div>
      <p class="mt-1 text-xs text-gray-400">
        When on, the API health watcher consumes an available spare for a disk
        it sees <strong>FAULTED</strong>, <strong>UNAVAIL</strong> or
        <strong>REMOVED</strong> on two consecutive checks. It never acts during a
        running resilver or scrub, and never twice for the same disk. New pools
        default on; existing pools default off.
      </p>
    </div>
    <label class="inline-flex cursor-pointer items-center gap-2">
      <input
        type="checkbox"
        class="h-5 w-5"
        aria-label="Auto-replace failed disks with a hot spare"
        checked={autoReplace === true}
        disabled={busy || autoReplaceBusy || autoReplace === null}
        on:change={(e) => dispatch('autoReplace', e.currentTarget.checked)}
      />
      <span class="text-sm">{autoReplace === null ? 'loading…' : autoReplace ? 'On' : 'Off'}</span>
    </label>
  </div>

  <p class="mb-3 text-xs text-gray-500">
    A spare is a standby disk in the pool. A spare consumed by auto-replace shows
    as <span class="font-mono text-xs">INUSE</span>; without a spare, use the
    <strong>Replace disk</strong> action on the failed vdev's row.
  </p>

  {#if spares.length === 0}
    <p class="text-sm text-gray-400">No hot spares in {poolName || 'this pool'}.</p>
  {:else}
    <div class="space-y-2">
      {#each spares as spare (spare.name)}
        <div class="flex flex-wrap items-center justify-between gap-2 rounded-lg bg-naslos-dark p-3">
          <div class="flex items-center gap-3">
            <span class="font-mono font-medium">{spare.name}</span>
            <span class="badge {inUse(spare) ? 'badge-warn' : 'badge-ok'}">{spare.state}</span>
            {#if inUse(spare)}
              <span class="text-xs text-amber-300">serving a failed disk</span>
            {/if}
          </div>
          <Button
            variant="danger"
            size="sm"
            disabled={busy || inUse(spare)}
            on:click={() => dispatch('remove', spare)}
          >
            Remove spare
          </Button>
        </div>
      {/each}
    </div>
  {/if}
</div>
