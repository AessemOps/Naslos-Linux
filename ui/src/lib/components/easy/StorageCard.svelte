<script lang="ts">
  import { onMount } from 'svelte';
  import { api, ApiError } from '$lib/api';
  import { formatBytes } from '$lib/format';
  import type { DashboardData } from '../dashboard/types';
  import type { Tone } from '$lib/status';
  import EasyCard from './EasyCard.svelte';

  let loading = true;
  let error = '';
  let tone: Tone = 'neutral';
  let statusLabel = '';
  let detail = '';

  async function load() {
    loading = true;
    error = '';
    try {
      const data = await api<DashboardData>('/api/dashboard');
      const pools = Array.isArray(data?.zfs?.pools) ? data.zfs.pools : [];
      const locked = Array.isArray(data?.zfs?.lockedDatasets) ? data.zfs.lockedDatasets : [];
      const total = pools.reduce((sum, pool) => sum + (Number(pool.size) || 0), 0);
      const used = pools.reduce((sum, pool) => sum + (Number(pool.alloc) || 0), 0);
      const reportedMax = pools.reduce(
        (max, pool) => Math.max(max, Number(pool.usagePercent) || 0),
        0
      );
      const percent = total > 0 ? (used / total) * 100 : reportedMax;
      const capacity =
        total > 0
          ? `${formatBytes(used)} of ${formatBytes(total)} used (${percent.toFixed(0)}%)`
          : 'Capacity is not reported yet.';
      const unhealthy = pools.filter(
        (pool) => (pool.health || '').trim().toUpperCase() !== 'ONLINE'
      );

      if (pools.length === 0 && locked.length === 0) {
        tone = 'neutral';
        statusLabel = 'No storage yet';
        detail = 'There are no storage pools on this node yet.';
        return;
      }

      if (unhealthy.length > 0) {
        const names = unhealthy
          .map((pool) => `${pool.name} is ${(pool.health || 'unknown').toLowerCase()}`)
          .join('; ');
        const severe = unhealthy.some((pool) =>
          ['FAULTED', 'UNAVAIL', 'REMOVED', 'OFFLINE'].includes(
            (pool.health || '').toUpperCase()
          )
        );
        tone = severe ? 'bad' : 'warn';
        statusLabel = `${unhealthy.length} pool${unhealthy.length === 1 ? '' : 's'} need${unhealthy.length === 1 ? 's' : ''} attention`;
        detail = `${names}. ${capacity}`;
        return;
      }

      if (locked.length > 0) {
        tone = 'warn';
        statusLabel = `${locked.length} locked item${locked.length === 1 ? '' : 's'}`;
        detail = `${locked.length} encrypted dataset${locked.length === 1 ? ' is' : 's are'} locked until an administrator unlocks ${locked.length === 1 ? 'it' : 'them'}. ${capacity}`;
        return;
      }

      if (total > 0 && percent >= 90) {
        tone = percent >= 95 ? 'bad' : 'warn';
        statusLabel = 'Storage is almost full';
        detail = `${capacity}. Free up space or add storage soon.`;
        return;
      }

      tone = 'ok';
      statusLabel = 'Storage is healthy';
      detail = `${pools.length} pool${pools.length === 1 ? '' : 's'} online · ${capacity}`;
    } catch (e) {
      error =
        e instanceof ApiError && e.status === 403
          ? 'Only an administrator can view storage health.'
          : 'Could not check storage health. Try again.';
    } finally {
      loading = false;
    }
  }

  onMount(load);
</script>

<EasyCard
  id="storage"
  title="Storage"
  icon="database"
  {loading}
  loadingText="Checking storage…"
  {error}
  onRetry={load}
  {tone}
  {statusLabel}
  {detail}
  linkHref="/pools"
  linkLabel="View storage"
/>
