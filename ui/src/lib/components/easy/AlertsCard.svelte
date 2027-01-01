<script lang="ts">
  import { onMount } from 'svelte';
  import { api } from '$lib/api';
  import type { DashboardData, UpsStatus } from '../dashboard/types';
  import { isAdmin } from '$lib/stores/shell';
  import type { Tone } from '$lib/status';
  import EasyCard from './EasyCard.svelte';

  const CHANNELS = [
    { label: 'ntfy', path: '/api/notifications' },
    { label: 'webhook', path: '/api/notifications/webhook' },
    { label: 'email', path: '/api/notifications/smtp' },
    { label: 'syslog', path: '/api/notifications/syslog' }
  ];

  let loading = true;
  let error = '';
  let tone: Tone = 'neutral';
  let statusLabel = '';
  let detail = '';

  async function load() {
    loading = true;
    error = '';
    try {
      const checks: Promise<unknown>[] = [api<DashboardData>('/api/dashboard')];
      if ($isAdmin) {
        checks.push(api<UpsStatus>('/api/system/ups/status'));
        for (const channel of CHANNELS) checks.push(api<any>(channel.path));
      }
      const settled = (await Promise.allSettled(checks)) as PromiseSettledResult<any>[];

      const dashboard = settled[0];
      const ups = $isAdmin ? settled[1] : null;
      if (dashboard.status === 'rejected' && (!ups || ups.status === 'rejected')) {
        error = 'Could not check alerts. Try again.';
        return;
      }

      const issues: string[] = [];
      if (dashboard.status === 'fulfilled') {
        const data = dashboard.value as DashboardData;
        const pools = Array.isArray(data?.zfs?.pools) ? data.zfs.pools : [];
        for (const pool of pools) {
          if ((pool.health || '').trim().toUpperCase() !== 'ONLINE') {
            issues.push(`${pool.name} pool is ${(pool.health || 'unknown').toLowerCase()}`);
          }
        }
        const locked = Array.isArray(data?.zfs?.lockedDatasets) ? data.zfs.lockedDatasets : [];
        if (locked.length > 0) {
          issues.push(
            `${locked.length} encrypted dataset${locked.length === 1 ? ' is' : 's are'} locked`
          );
        }
      }
      if (ups && ups.status === 'fulfilled') {
        const status = ups.value as UpsStatus | undefined;
        if (status?.onBattery || status?.phase === 'on-battery') {
          issues.push('The UPS is running on battery');
        }
        if (status?.lowBattery) issues.push('The UPS battery is low');
        if (status?.phase === 'shutting-down') {
          issues.push('The node is shutting down on UPS power');
        }
      }

      let channelNames: string[] | null = null;
      let channelCheckFailed = false;
      let channelPartialFailure = false;
      if ($isAdmin) {
        const channelSettled = settled.slice(2);
        const rejectedChannels = channelSettled.filter((result) => result.status === 'rejected').length;
        channelCheckFailed = rejectedChannels === channelSettled.length;
        channelPartialFailure = rejectedChannels > 0 && !channelCheckFailed;
        if (!channelCheckFailed) {
          channelNames = [];
          for (let index = 0; index < CHANNELS.length; index += 1) {
            const result = channelSettled[index];
            if (
              result?.status === 'fulfilled' &&
              result.value &&
              typeof result.value === 'object' &&
              result.value.enabled === true
            ) {
              channelNames.push(CHANNELS[index].label);
            }
          }
        }
      }

      const partial =
        dashboard.status === 'rejected' || (ups && ups.status === 'rejected')
          ? ' Some checks could not run.'
          : '';
      let channelLine = '';
      if ($isAdmin) {
        if (channelCheckFailed) {
          channelLine = ' Alert settings could not be checked.';
        } else if (channelPartialFailure && channelNames && channelNames.length > 0) {
          channelLine = ` Alerts go to ${channelNames.join(', ')}. Some alert settings could not be checked.`;
        } else if (channelPartialFailure) {
          channelLine = ' Some alert settings could not be checked.';
        } else if (channelNames && channelNames.length > 0) {
          channelLine = ` Alerts go to ${channelNames.join(', ')}.`;
        } else {
          channelLine = ' No alert channel is set up yet.';
        }
      }

      const adminNote = $isAdmin ? '' : ' Alert settings are admin only.';
      if (issues.length > 0) {
        tone = 'warn';
        statusLabel = `${issues.length} item${issues.length === 1 ? '' : 's'} need${issues.length === 1 ? 's' : ''} attention`;
        detail = `${issues.join('. ')}.${channelLine}${partial}${adminNote}`;
      } else {
        tone = 'ok';
        statusLabel = 'No active alerts';
        detail = `${$isAdmin ? 'Everything looks normal.' : 'Nothing needs attention right now.'}${channelLine}${partial}${adminNote}`;
      }
    } catch {
      error = 'Could not check alerts. Try again.';
    } finally {
      loading = false;
    }
  }

  onMount(load);
</script>

<EasyCard
  id="alerts"
  title="Alerts"
  icon="bell"
  {loading}
  loadingText="Checking alerts…"
  {error}
  onRetry={load}
  {tone}
  {statusLabel}
  {detail}
  linkHref="/notifications"
  linkLabel="Alert settings"
/>
