<script lang="ts">
  import { createEventDispatcher, onMount } from 'svelte';
  import { api } from '$lib/api';
  import { formatBytes } from '$lib/format';
  import type { DashboardData } from '../dashboard/types';
  import type { VersionInfo } from '../system/system';
  import StepActions from './StepActions.svelte';

  interface DiskInfo {
    device?: string;
    type?: string;
    isSystemDisk?: boolean;
    inPool?: string;
  }

  interface CatalogEntry {
    name?: string;
  }

  interface VirtCapabilities {
    kvm?: boolean;
  }

  const dispatch = createEventDispatcher<{ next: void; back: void }>();

  let loading = true;
  let version: VersionInfo | null = null;
  let dashboard: DashboardData | null = null;
  let disks: DiskInfo[] = [];
  let apps: CatalogEntry[] = [];
  let capabilities: VirtCapabilities | null = null;
  let vms: unknown[] = [];
  let systemError = '';
  let storageError = '';
  let appsError = '';
  let vmsError = '';

  async function load() {
    loading = true;
    systemError = '';
    storageError = '';
    appsError = '';
    vmsError = '';

    const [versionResult, dashboardResult, disksResult, appsResult, capsResult, vmsResult] =
      await Promise.allSettled([
        api<VersionInfo>('/api/system/version'),
        api<DashboardData>('/api/dashboard'),
        api<DiskInfo[]>('/api/disks'),
        api<CatalogEntry[]>('/api/apps'),
        api<VirtCapabilities>('/api/virt/capabilities'),
        api<unknown[]>('/api/virt/vms')
      ]);

    if (versionResult.status === 'fulfilled') version = versionResult.value ?? null;
    else {
      version = null;
      systemError = 'Could not read the Naslos/Talos versions.';
    }
    if (dashboardResult.status === 'fulfilled') {
      const data = dashboardResult.value;
      dashboard = data && typeof data === 'object' ? data : null;
    } else {
      dashboard = null;
      systemError = systemError
        ? `${systemError} Could not read host information.`
        : 'Could not read host information.';
    }

    if (disksResult.status === 'fulfilled' && Array.isArray(disksResult.value)) {
      disks = disksResult.value;
    } else {
      disks = [];
      storageError = 'Could not read the disks.';
    }

    if (appsResult.status === 'fulfilled' && Array.isArray(appsResult.value)) {
      apps = appsResult.value;
    } else {
      apps = [];
      appsError = 'Could not read installed apps.';
    }

    if (capsResult.status === 'fulfilled' && capsResult.value && typeof capsResult.value === 'object') {
      capabilities = capsResult.value;
    } else {
      capabilities = null;
      vmsError = 'Could not read virtual-machine support.';
    }
    if (vmsResult.status === 'fulfilled' && Array.isArray(vmsResult.value)) {
      vms = vmsResult.value;
    } else {
      vms = [];
      vmsError = vmsError
        ? `${vmsError} Could not read the virtual machines.`
        : 'Could not read the virtual machines.';
    }
    loading = false;
  }

  onMount(load);

  function kindLabel(raw: string | undefined): string {
    const type = (raw ?? '').trim().toUpperCase();
    if (type === 'HDD') return 'HDD';
    if (type === 'SSD' || type === 'NVME' || type === 'SD') return 'SSD/NVMe';
    return 'unknown';
  }

  $: freeDisks = disks.filter((disk) => !disk.isSystemDisk && !disk.inPool);
  $: freeKindCounts = (() => {
    const counts = new Map<string, number>();
    for (const disk of freeDisks) {
      const label = kindLabel(disk.type);
      counts.set(label, (counts.get(label) ?? 0) + 1);
    }
    return Array.from(counts.entries()).sort(([a], [b]) => a.localeCompare(b));
  })();
  $: pools = Array.isArray(dashboard?.zfs?.pools) ? dashboard!.zfs!.pools : [];
  $: memTotal = Number(dashboard?.memory?.total) || 0;
  $: cores = Number(dashboard?.cpu?.cores) || 0;
  $: anyError = Boolean(systemError || storageError || appsError || vmsError);
</script>

<div>
  <p class="mb-5 text-sm text-gray-400">
    Welcome to Naslos. This quick check shows what the node found before we set up storage, folders
    and the household defaults.
  </p>

  <div class="grid gap-4 sm:grid-cols-2" data-testid="setup-health-cards">
    <section class="card" aria-labelledby="setup-health-system" data-testid="setup-health-system">
      <h3 id="setup-health-system" class="text-lg font-bold">System</h3>
      {#if loading}
        <p class="mt-1 text-sm text-gray-400" role="status" aria-busy="true">Checking the system…</p>
      {:else}
        {#if systemError}
          <p class="mt-1 text-sm text-red-300" role="alert">{systemError}</p>
        {/if}
        <p class="mt-1 text-sm text-gray-400">
          {dashboard?.system?.hostname || 'This server'} is ready.
        </p>
        <dl class="mt-3 space-y-1 text-sm">
          <div class="flex justify-between gap-3">
            <dt class="text-gray-500">Naslos</dt>
            <dd class="font-mono">{version?.naslosVersion || '—'}</dd>
          </div>
          <div class="flex justify-between gap-3">
            <dt class="text-gray-500">Talos</dt>
            <dd class="font-mono">{version?.talosVersion || '—'}</dd>
          </div>
          <div class="flex justify-between gap-3">
            <dt class="text-gray-500">Kubernetes</dt>
            <dd class="font-mono">{version?.kubernetesVersion || '—'}</dd>
          </div>
        </dl>
      {/if}
    </section>

    <section class="card" aria-labelledby="setup-health-storage" data-testid="setup-health-storage">
      <h3 id="setup-health-storage" class="text-lg font-bold">Storage</h3>
      {#if loading}
        <p class="mt-1 text-sm text-gray-400" role="status" aria-busy="true">Checking disks…</p>
      {:else if storageError}
        <p class="mt-1 text-sm text-red-300" role="alert">{storageError}</p>
      {:else}
        <p class="mt-1 text-sm text-gray-400">
          {#if freeDisks.length > 0}
            {freeDisks.length} free disk{freeDisks.length === 1 ? '' : 's'} ready for storage.
          {:else}
            No free disks were found for new storage.
          {/if}
        </p>
        {#if freeKindCounts.length > 0}
          <ul class="mt-3 space-y-1 text-sm">
            {#each freeKindCounts as [kind, count] (kind)}
              <li class="flex justify-between gap-3">
                <span class="text-gray-500">{kind}</span>
                <span class="font-mono">{count}</span>
              </li>
            {/each}
          </ul>
        {/if}
        {#if pools.length > 0}
          <p class="mt-3 text-xs text-gray-500">
            {pools.length} existing pool{pools.length === 1 ? '' : 's'}: {pools
              .map((pool) => pool.name)
              .join(', ')}
          </p>
        {/if}
      {/if}
    </section>

    <section class="card" aria-labelledby="setup-health-apps" data-testid="setup-health-apps">
      <h3 id="setup-health-apps" class="text-lg font-bold">Apps</h3>
      {#if loading}
        <p class="mt-1 text-sm text-gray-400" role="status" aria-busy="true">Checking apps…</p>
      {:else if appsError}
        <p class="mt-1 text-sm text-red-300" role="alert">{appsError}</p>
      {:else}
        <p class="mt-1 text-sm text-gray-400">
          {apps.length === 0
            ? 'No apps installed yet.'
            : `${apps.length} app${apps.length === 1 ? '' : 's'} installed.`}
        </p>
      {/if}
    </section>

    <section class="card" aria-labelledby="setup-health-vms" data-testid="setup-health-vms">
      <h3 id="setup-health-vms" class="text-lg font-bold">Virtual machines</h3>
      {#if loading}
        <p class="mt-1 text-sm text-gray-400" role="status" aria-busy="true">
          Checking virtual machines…
        </p>
      {:else}
        {#if vmsError}
          <p class="mt-1 text-sm text-red-300" role="alert">{vmsError}</p>
        {/if}
        {#if capabilities}
          <p class="mt-1 text-sm text-gray-400">
            KVM is {capabilities.kvm ? 'available' : 'not available'} on this node.
          </p>
        {/if}
        <p class="mt-2 text-sm text-gray-400">
          {memTotal > 0 ? formatBytes(memTotal) : 'Unknown'} RAM · {cores > 0
            ? `${cores} core${cores === 1 ? '' : 's'}`
            : 'unknown cores'}{vms.length > 0
            ? ` · ${vms.length} VM${vms.length === 1 ? '' : 's'}`
            : ''}
        </p>
      {/if}
    </section>
  </div>

  {#if anyError && !loading}
    <div class="mt-4">
      <button type="button" class="btn btn-sm btn-secondary" on:click={load}>Retry checks</button>
    </div>
  {/if}

  <StepActions showBack={false} nextLabel="Get started" on:next={() => dispatch('next')} />
</div>
