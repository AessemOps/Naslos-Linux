<script lang="ts">
  // Hot spares (FR-STO-13). A spare is listed with its state so an operator
  // can remove an idle one. It is NOT auto-activated: no ZED service runs on
  // this platform, so a failed disk must be replaced by hand.
  import { createEventDispatcher } from 'svelte';
  import Button from '$lib/components/Button.svelte';

  interface Spare {
    name: string;
    state: string;
  }

  export let spares: Spare[] = [];
  export let poolName = '';
  export let busy = false;

  export let onAdd: () => void = () => {};

  const dispatch = createEventDispatcher<{ remove: Spare }>();

  function inUse(spare: Spare): boolean {
    return spare.state.toUpperCase() === 'INUSE';
  }
</script>

<div class="card mt-6">
  <div class="mb-4 flex flex-wrap items-center justify-between gap-2">
    <h2 class="text-xl font-bold">Hot spares</h2>
    <Button variant="secondary" size="sm" on:click={onAdd}>Add Hot Spare</Button>
  </div>
  <p class="mb-3 text-xs text-gray-500">
    A spare is a standby disk in the pool. The <code class="font-mono text-xs">siderolabs/zfs</code>
    extension ships the ZED binary but starts no ZED service, so a spare is
    <strong>not activated automatically</strong>: replace a failed disk by hand with
    <code class="font-mono text-xs">zpool replace {poolName} &lt;failed&gt; &lt;spare&gt;</code>.
  </p>

  {#if spares.length === 0}
    <p class="text-sm text-gray-400">No hot spares in this pool.</p>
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
