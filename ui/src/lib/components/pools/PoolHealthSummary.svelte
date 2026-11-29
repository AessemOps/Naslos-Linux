<script lang="ts">
  // Pool health overview: the four headline cards, the I/O counters when the
  // API reports them, and the vdev tree. The device states render through the
  // shared StatusBadge so no page-local colour table is needed.
  import StatusBadge from '$lib/components/StatusBadge.svelte';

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

  export let health: PoolHealth;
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

{#if health.special}
  <div class="card mt-6" data-testid="special-vdev">
    <h2 class="mb-2 text-xl font-bold">Special (metadata) vdev</h2>
    <p class="mb-3 text-xs text-gray-500">
      Holds metadata (and small blocks, per dataset <code class="font-mono text-xs">special_small_blocks</code>).
      This vdev cannot be removed, and losing it loses the whole pool.
    </p>
    <div class="rounded-lg bg-naslos-dark p-3">
      <div class="flex flex-wrap items-center justify-between gap-2">
        <span class="font-mono font-medium">{health.special.name}</span>
        <StatusBadge state={health.special.state} />
      </div>
      <div class="mt-2 space-y-1 border-l-2 border-naslos-border pl-4">
        {#each health.special.devices ?? [] as vdev (vdev.name)}
          <div class="flex flex-wrap items-center justify-between gap-2 text-sm">
            <div class="flex items-center gap-2">
              <span class="text-gray-500" aria-hidden="true">└</span>
              <span class="font-mono">{vdev.name}</span>
              <StatusBadge state={vdev.state} />
            </div>
            {#if vdev.devices && vdev.devices.length > 0}
              <div class="font-mono text-xs text-gray-500">
                {vdev.devices.map((d) => d.name).join(', ')}
              </div>
            {/if}
          </div>
          {#if vdev.devices && vdev.devices.length > 0}
            <div class="ml-4 space-y-1 border-l-2 border-naslos-border pl-4">
              {#each vdev.devices as disk (disk.name)}
                <div class="flex flex-wrap items-center justify-between gap-2 text-sm">
                  <div class="flex items-center gap-2">
                    <span class="text-gray-500" aria-hidden="true">└</span>
                    <span class="font-mono">{disk.name}</span>
                    <StatusBadge state={disk.state} />
                  </div>
                  <div class="font-mono text-xs text-gray-500">
                    Read: {disk.read || '0'} · Write: {disk.write || '0'} · Cksum: {disk.cksum || '0'}
                  </div>
                </div>
              {/each}
            </div>
          {/if}
        {/each}
      </div>
    </div>
  </div>
{/if}

<div class="card mt-6">
  <h2 class="mb-4 text-xl font-bold">Device Configuration</h2>
  <div class="space-y-2">
    {#each health.config as dev (dev.name)}
      <div class="rounded-lg bg-naslos-dark p-3">
        <div class="flex flex-wrap items-center justify-between gap-2">
          <div class="flex flex-wrap items-center gap-3">
            <span class="font-mono font-medium">{dev.name}</span>
            <StatusBadge state={dev.state} />
          </div>
          <div class="font-mono text-xs text-gray-500">
            Read: {dev.read || '0'} · Write: {dev.write || '0'} · Cksum: {dev.cksum || '0'}
          </div>
        </div>
        {#if dev.devices && dev.devices.length > 0}
          <div class="mt-2 space-y-1 border-l-2 border-naslos-border pl-4">
            {#each dev.devices as child (child.name)}
              <div class="flex flex-wrap items-center justify-between gap-2 text-sm">
                <div class="flex items-center gap-2">
                  <span class="text-gray-500" aria-hidden="true">└</span>
                  <span class="font-mono">{child.name}</span>
                  <StatusBadge state={child.state} />
                </div>
                <div class="font-mono text-xs text-gray-500">
                  Read: {child.read || '0'} · Write: {child.write || '0'} · Cksum: {child.cksum || '0'}
                </div>
              </div>
            {/each}
          </div>
        {/if}
      </div>
    {/each}
  </div>
</div>
