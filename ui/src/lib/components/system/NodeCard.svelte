<script lang="ts">
  import Button from '../Button.svelte';

  export let rebooting = false;
  export let shuttingDown = false;
  export let operationActive = false;
  export let onReboot: () => void = () => {};
  export let onShutdown: () => void = () => {};

  $: busy = rebooting || shuttingDown || operationActive;
</script>

<section class="card mb-6" aria-labelledby="system-node">
  <div class="flex flex-wrap items-start justify-between gap-4">
    <div>
      <h2 id="system-node" class="text-lg font-bold">Node</h2>
      <p class="mt-1 text-sm text-gray-400">
        Reboot or gracefully shut down the Talos node. Shares and apps go offline until it returns.
      </p>
      {#if rebooting}
        <p class="mt-2 text-sm text-amber-300">node rebooting, reconnecting...</p>
      {:else if shuttingDown}
        <p class="mt-2 text-sm text-amber-300">node shutting down; power it back on physically or via IPMI/WoL when ready.</p>
      {:else if operationActive}
        <p class="mt-2 text-sm text-amber-300">an operation is running</p>
      {/if}
    </div>
    <div class="flex flex-wrap gap-2">
      <Button
        variant="secondary"
        loading={rebooting}
        disabled={busy}
        on:click={onReboot}
      >
        {rebooting ? 'Rebooting...' : 'Reboot node'}
      </Button>
      <Button
        variant="danger"
        loading={shuttingDown}
        disabled={busy}
        on:click={onShutdown}
      >
        {shuttingDown ? 'Shutting down...' : 'Shut down node'}
      </Button>
    </div>
  </div>
</section>
