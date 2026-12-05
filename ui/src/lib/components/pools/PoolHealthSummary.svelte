<script lang="ts">
  // Pool health overview: the four headline cards, the I/O counters when the
  // API reports them, and the vdev tree. The device states render through the
  // shared StatusBadge so no page-local colour table is needed.
  import StatusBadge from '$lib/components/StatusBadge.svelte';
  import VdevNode from '$lib/components/pools/VdevNode.svelte';

  interface PoolDevice {
    name: string;
    state: string;
    read: string;
    write: string;
    cksum: string;
    devices?: PoolDevice[];
  }

  interface PoolIOStats {
    readOps: string;
    writeOps: string;
    readBW: string;
    writeBW: string;
  }

  interface PoolHealth {
    name: string;
    state: string;
    scan: string;
    errors: string;
    config: PoolDevice[];
    ioStats: PoolIOStats;
    expand?: PoolExpand;
    special?: PoolDevice;
    scanStatus?: PoolScan;
  }

  interface PoolExpand {
    vdev: string;
    state: string;
    inProgress: boolean;
    copied: string;
    total: string;
    percent: string;
    rate: string;
    remaining: string;
    detail: string;
  }

  interface PoolScan {
    function: string;
    state: string;
    inProgress: boolean;
    percent: string;
    rate: string;
    remaining: string;
    detail: string;
  }

  export let health: PoolHealth;
  /// Called when a vdev action button is pressed; the pool page opens the
  /// matching modal (FR-STO-16).
  export let onAction: (action: string, device: string, vdev: string) => void = () => {};
</script>

<div class="grid grid-cols-1 gap-4 md:grid-cols-4">
  <div class="card">
    <div class="mb-2 text-sm text-gray-400">State</div>
    <StatusBadge state={health.state} unknownTone="bad" />
  </div>
  <div class="card">
    <div class="mb-1 text-sm text-gray-400">Scan Status</div>
    <div class="text-lg font-medium">{health.scan || '—'}</div>
  </div>
  <div class="card">
    <div class="mb-1 text-sm text-gray-400">Errors</div>
    {#if health.errors && health.errors !== 'No known data errors'}
      <StatusBadge tone="warn" label="Errors reported" />
      <p class="mt-2 break-words text-xs text-gray-400">{health.errors}</p>
    {:else}
      <div class="text-lg font-medium">{health.errors || '—'}</div>
    {/if}
  </div>
  <div class="card">
    <div class="mb-1 text-sm text-gray-400">Devices</div>
    <div class="text-2xl font-bold text-naslos-link">{health.config.length}</div>
  </div>
</div>

{#if health.expand}
  <div class="card mt-6" data-testid="raidz-expansion">
    <h2 class="mb-2 text-xl font-bold">
      RAIDZ expansion {health.expand.inProgress ? 'in progress' : 'completed'}
    </h2>
    <p class="text-sm text-gray-400">
      {#if health.expand.vdev}
        <span class="font-mono">{health.expand.vdev}</span> ·
      {/if}
      {health.expand.detail}
    </p>
    {#if health.expand.inProgress}
      {#if health.expand.percent}
        <div class="mt-3 h-2 w-full overflow-hidden rounded bg-naslos-border">
          <div
            class="h-full bg-naslos-primary transition-all"
            style="width: {health.expand.percent}%"
          ></div>
        </div>
      {/if}
      <div class="mt-2 flex flex-wrap gap-4 text-sm text-gray-300">
        {#if health.expand.copied || health.expand.total}
          <span>Copied {health.expand.copied} of {health.expand.total}</span>
        {/if}
        {#if health.expand.percent}<span>{health.expand.percent}% done</span>{/if}
        {#if health.expand.rate}<span>{health.expand.rate}</span>{/if}
        {#if health.expand.remaining}<span>{health.expand.remaining} remaining</span>{/if}
      </div>
      <p class="mt-2 text-xs text-gray-500">
        The pool stays usable while it reflows. Do not remove the new disk or reboot the node.
      </p>
    {:else}
      <p class="mt-2 text-xs text-gray-500">
        The vdev now has its new width. Capacity shows up as the reflow completes.
      </p>
    {/if}
  </div>
{/if}

{#if health.ioStats && (health.ioStats.readOps || health.ioStats.writeOps)}
  <div class="card mt-6">
    <h2 class="mb-4 text-xl font-bold">I/O Statistics</h2>
    <div class="grid grid-cols-2 gap-4 md:grid-cols-4">
      <div>
        <div class="text-sm text-gray-400">Read Ops</div>
        <div class="font-mono text-lg font-medium">{health.ioStats.readOps || '—'}</div>
      </div>
      <div>
        <div class="text-sm text-gray-400">Write Ops</div>
        <div class="font-mono text-lg font-medium">{health.ioStats.writeOps || '—'}</div>
      </div>
      <div>
        <div class="text-sm text-gray-400">Read Bandwidth</div>
        <div class="font-mono text-lg font-medium">{health.ioStats.readBW || '—'}</div>
      </div>
      <div>
        <div class="text-sm text-gray-400">Write Bandwidth</div>
        <div class="font-mono text-lg font-medium">{health.ioStats.writeBW || '—'}</div>
      </div>
    </div>
  </div>
{/if}

{#if health.scanStatus?.inProgress}
  <div class="card mt-6" data-testid="scan-progress">
    <h2 class="mb-2 text-xl font-bold">
      {health.scanStatus.function === 'resilver' ? 'Resilver in progress' : 'Scrub in progress'}
    </h2>
    <p class="text-sm text-gray-400">{health.scanStatus.detail}</p>
    {#if health.scanStatus.percent}
      <div class="mt-3 h-2 w-full overflow-hidden rounded bg-naslos-border">
        <div
          class="h-full bg-naslos-primary transition-all"
          style="width: {health.scanStatus.percent}%"
        ></div>
      </div>
    {/if}
    <div class="mt-2 flex flex-wrap gap-4 text-sm text-gray-300">
      {#if health.scanStatus.percent}<span>{health.scanStatus.percent}% done</span>{/if}
      {#if health.scanStatus.rate}<span>{health.scanStatus.rate}</span>{/if}
      {#if health.scanStatus.remaining}<span>{health.scanStatus.remaining} remaining</span>{/if}
    </div>
    <p class="mt-2 text-xs text-gray-500">
      The pool stays usable while it reflows. Do not remove the new disk or reboot the node.
    </p>
  </div>
{/if}

{#if health.special}
  <div class="card mt-6" data-testid="special-vdev">
    <h2 class="mb-2 text-xl font-bold">Special (metadata) vdev</h2>
    <p class="mb-3 text-xs text-gray-500">
      Holds metadata (and small blocks, per dataset <code class="font-mono text-xs">special_small_blocks</code>).
      This vdev cannot be removed, and losing it loses the whole pool.
    </p>
    <div class="space-y-2">
      {#each health.special.devices ?? [] as vdev (vdev.name)}
        <VdevNode node={vdev} kind="special" depth={0} {onAction} />
      {/each}
    </div>
  </div>
{/if}

<div class="card mt-6" data-testid="device-config">
  <h2 class="mb-4 text-xl font-bold">Device Configuration</h2>
  {#if health.config[0]?.devices?.length}
    <div class="space-y-2">
      {#each health.config[0].devices as vdev (vdev.name)}
        <VdevNode node={vdev} kind="data" depth={0} {onAction} />
      {/each}
    </div>
  {:else}
    <p class="text-sm text-gray-400">No vdevs reported.</p>
  {/if}
</div>
